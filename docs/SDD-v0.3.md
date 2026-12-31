# clipaz v0.3: Windows Installer and Releases

> **Status:** Active. Follows [v0.2](SDD-v0.2.md) (slices 7–11, merged).

v0.2 works on Windows, but users have to download `clipaz.exe` from CI artifacts and install FFmpeg separately. v0.3 packages `clipaz.exe` and a pinned `ffmpeg.exe` into a one-click Windows installer and a portable `.zip`, published on GitHub Releases.

**Done means:** someone on a fresh Windows 10/11 PC downloads `clipaz-0.3.0-windows-x64-setup.exe` from GitHub Releases, double-clicks it (no admin prompt, no separate FFmpeg install), launches `clipaz` from the Start Menu, presses `Ctrl+F10`, and gets a playable `.mp4` clip in their Videos folder.

## 1. Scope

**In**
- Explicit, deterministic lookup that prefers `ffmpeg.exe` beside `clipaz.exe` over `PATH` for both capture and saving on Windows.
- A pinned, SHA-256-verified Windows `x64` GPLv3 static FFmpeg (>= 7.1, with `ddagrab` and H.264 encoders `libx264`, `h264_nvenc`, `h264_amf`, and `h264_qsv`) fetched from a permanent project mirror along with its corresponding source archive (built from pinned commits) and license notices.
- Per-user Inno Setup Windows installer (`clipaz-<version>-windows-x64-setup.exe`): no UAC prompt, Start Menu shortcut, optional Desktop shortcut, `AppMutex`-protected clean upgrades and uninstalls, and clean in-place upgrades.
- Portable archive (`clipaz-<version>-windows-x64-portable.zip`) with the same bundled files (`clipaz.exe`, `ffmpeg.exe`, `LICENSE`, `LICENSE-FFMPEG.txt`, and `THIRD-PARTY-NOTICES.txt`).
- Automated tag-triggered GitHub Release workflow (`v*` tag pushes) publishing the installer, portable `.zip`, corresponding FFmpeg source archive, and `SHA256SUMS.txt`.

**Out**

| Left out | Why |
|---|---|
| Code signing / EV certificate | Requires a paid certificate and signing infrastructure; README continues to note the one-time SmartScreen prompt. |
| Auto-updater | Users can download and run a newer installer over the old one in place. |
| Start with Windows option | Can be added later once system tray / start-minimised exists. |
| Custom `.ico` app icon | Keeps v0.3 strictly focused on packaging and distribution. |
| Linux packages (`.deb`, `.rpm`, Flatpak, AppImage) | Separate effort; Linux stays source/binary build for now. |
| Audio | Its own version. |

## 2. Design

```text
git tag v0.3.0 ─► .github/workflows/release.yml
                      │
                      ├─ verify (tag push matches Cargo.toml; fmt + clippy --locked + test --locked)
                      ├─ package-windows.yml (reusable workflow, windows-latest)
                      │    ├─ cargo build --release --locked (static CRT)
                      │    ├─ fetch-ffmpeg.ps1 (mirrored BtbN GPLv3 binary + source archive, SHA-256, ddagrab/encoders + encode test)
                      │    ├─ package.ps1 (cargo-about --fail --locked + Hack font + ffmpeg.json notices + bundle staging)
                      │    │    ├─ clipaz-0.3.0-windows-x64-portable.zip
                      │    │    ├─ clipaz-0.3.0-windows-x64-setup.exe (Inno Setup 6)
                      │    │    ├─ ffmpeg-<ffmpeg-version>-source.tar.gz
                      │    │    └─ SHA256SUMS.txt
                      │    └─ smoke test: sentinel data → install → launch clipaz.exe & assert mutex aborts setup/uninstall → stop process tree & await all PIDs → install #2 (upgrade) → uninstall → verify cleanup & data survival
                      └─ publish GitHub Release with all 4 assets (tag push only)
```

**Files**

| File | Change |
|---|---|
| `src/ffmpeg.rs` | New: shared `resolve_sibling_binary`, `resolve_ffmpeg_binary_near`, and `resolve_ffmpeg_binary` helpers (bundled sibling `ffmpeg.exe` before `PATH` on Windows; `ffmpeg` on Linux) |
| `src/capture/windows.rs`, `src/main.rs`, `src/lib.rs` | Export `pub mod ffmpeg`; resolve FFmpeg once in `main()` and move it into the `EngineHandle::spawn` closure (`start_capture_app(&ffmpeg, settings)`), passing it to `WindowsCapture::start(program, ...)` (naming `program` in `missing_ffmpeg_error`) and the existing `FfmpegSaver::with_binary(program)` |
| `src/app_mutex.rs`, `src/main.rs`, `src/lib.rs` | New: `pub mod app_mutex` in `src/lib.rs` with `pub const APP_MUTEX_NAME`, `pub fn encode_utf16_null`, and `pub fn acquire_app_mutex` (Windows `CreateMutexW` handle kept open until process exit so Inno Setup detects running instances during both upgrade and uninstall) |
| `LICENSE` | New: top-level `MIT` license for `clipaz` (also set `license = "MIT"` in `Cargo.toml` and ship in every Windows bundle) |
| `packaging/about.toml`, `packaging/about.hbs` | New: `cargo-about` configuration and unescaped (`{{{text}}}`) template generating Rust crate notices and `egui` embedded font notices (including verbatim `Hack-Regular.txt` Source Foundry / Bitstream license text) |
| `packaging/windows/build-ffmpeg-source-archive.sh` | New: Docker-based script (run when pinning/updating FFmpeg) that checks out `BtbN/FFmpeg-Builds` at `btbn_commit`, runs `download.sh` with `GITHUB_REPOSITORY=BtbN/FFmpeg-Builds`, filters downloaded sources to `win64 gpl` stages via `ffbuild_enabled`, records `SCRIPT_REPO`/`SCRIPT_COMMIT` library versions into `ffmpeg.json`, adds FFmpeg at `ffmpeg_commit`, and produces `ffmpeg-<ffmpeg-version>-source.tar.gz` |
| `packaging/windows/ffmpeg.json` | New: pinned permanent mirror URLs and SHA-256 checksums for the `BtbN/FFmpeg-Builds` `win64-gpl` static binary archive and its corresponding source archive, exact `ffmpeg_commit`, `btbn_commit`, `libraries` (`[{ name, repo, commit }]`), and `license` (`"GPL-3.0"`) |
| `packaging/windows/fetch-ffmpeg.ps1` | New: downloads and SHA-256-verifies both the mirrored FFmpeg binary archive and corresponding source archive, extracts `ffmpeg.exe` + `LICENSE.txt` (as `LICENSE-FFMPEG.txt`), checks `ddagrab` + H.264 encoders (`libx264`, `h264_nvenc`, `h264_amf`, `h264_qsv`), and runs a short `libx264` → MPEG-TS → `.mp4` encode smoke test |
| `packaging/windows/clipaz.iss` | New: Inno Setup 6 installer script (per-user, LZMA2, `AppMutex` + `CloseApplications=yes`, installs all 5 bundle files, Start Menu + optional Desktop shortcut, clean upgrade/uninstall) |
| `packaging/windows/package.ps1` | New: runs `cargo about generate --fail --locked -c packaging/about.toml packaging/about.hbs`, appends the FFmpeg GPLv3 and bundled library versions section from `packaging/windows/ffmpeg.json` into `THIRD-PARTY-NOTICES.txt`, stages all 5 bundle files, creates the portable `.zip`, runs `ISCC.exe`, copies the verified FFmpeg source archive into `dist/`, and writes `SHA256SUMS.txt` |
| `.github/workflows/package-windows.yml` | New: path-filtered `pull_request` + `workflow_call` reusable workflow that builds, packages, verifies notice markers, and runs the Windows live-`clipaz.exe` mutex-abort and install/upgrade/uninstall smoke test |
| `.github/workflows/release.yml` | New: verifies, calls `package-windows.yml`, and publishes all 4 Windows release assets on `v*` tag pushes (plus `workflow_dispatch` dry run) |
| `README.md`, `Cargo.toml`, `Cargo.lock`, `.gemini/thermo-nuclear-review.md` | Document the installer/portable release, set `license = "MIT"` and enable `windows-sys` mutex features in `Cargo.toml`, bump `Cargo.toml` + `Cargo.lock` to `0.3.0`, and point review rubric at `SDD-v0.3.md` |

**New Rust dependencies:** no new crates. Enable `Win32_Foundation`, `Win32_Security`, and `Win32_System_Threading` features on the existing Windows-only `windows-sys` dependency for `CreateMutexW`. Inno Setup 6 is pre-installed on GitHub Actions `windows-latest`.

## 3. Rules

The hard invariants in [the review rubric](../.gemini/thermo-nuclear-review.md) and [the v0.2 rules](SDD-v0.2.md#3-rules) still apply. v0.3 adds three:

1. **No unverified binaries:** FFmpeg binaries and their corresponding source archive are always fetched from pinned permanent mirror URLs and verified against committed SHA-256 checksums before packaging.
2. **Bundled FFmpeg wins:** when `ffmpeg.exe` sits beside `clipaz.exe`, both capture and saving must invoke that exact executable, never an older or broken `ffmpeg` on `PATH`.
3. **Uninstalling never deletes user data:** uninstalling `clipaz` removes installed program files and shortcuts only; saved clips in `<Videos>\clipaz` and saved settings are never touched.

Each slice is one branch and one PR, written test-first where Rust code changes, and leaves a working app.

## 4. Slices

### Slice 12: Explicit bundled FFmpeg lookup

This slice intentionally replaces the v0.2 decision ([`docs/SDD-v0.2.md`](SDD-v0.2.md#slice-7-windows-capture) relied on Rust `std::process::Command` currently searching the application directory before `PATH` on Windows). Because `std` does not guarantee that search order as a stability contract, resolving an explicit path beside `clipaz.exe` hardens lookup against future `std` or environment changes and makes sibling preference directly testable.

**Tasks**
- [ ] 12.1 Add `src/ffmpeg.rs` (exported as `pub mod ffmpeg;` in `src/lib.rs`) with `resolve_sibling_binary(exe_path: Option<&Path>, binary_name: &str, fallback: &str) -> OsString`, `resolve_ffmpeg_binary_near(exe_path: Option<&Path>) -> OsString`, and `resolve_ffmpeg_binary() -> OsString`
- [ ] 12.2 Update `WindowsCapture::start` to require `program: &OsStr` (including `program` in `missing_ffmpeg_error`), resolve the FFmpeg binary once in `main()`, and move it into the `EngineHandle::spawn` closure (`start_capture_app(&ffmpeg, settings)`) so both `WindowsCapture::start` and `FfmpegSaver::with_binary` share that single resolved path for the entire process lifetime
- [ ] 12.3 Point `.gemini/thermo-nuclear-review.md` at `docs/SDD-v0.3.md`

**Spec**
- `resolve_sibling_binary(exe_path: Option<&Path>, binary_name: &str, fallback: &str) -> OsString` takes an injected executable path (deterministic for a given path and filesystem state) and is compiled unconditionally on all platforms:
  - If `exe_path` has a parent directory containing an existing file named `binary_name` (checked via `is_file()`, not `exists()`, so a directory with that name is ignored), return that full path; otherwise return `OsString::from(fallback)`.
- `resolve_ffmpeg_binary_near(exe_path: Option<&Path>) -> OsString` is compiled on all platforms and dispatches via `if cfg!(windows)`:
  - When `cfg!(windows)` is true, calls `resolve_sibling_binary(exe_path, "ffmpeg.exe", "ffmpeg")`.
  - Otherwise returns `OsString::from("ffmpeg")`.
  - Using `if cfg!(windows)` instead of a `#[cfg]` split ensures `exe_path` and `resolve_sibling_binary` are always type-checked and used on Linux, avoiding unused-parameter and dead-code errors under `cargo clippy --all-targets -- -D warnings`.
- `resolve_ffmpeg_binary() -> OsString` calls `resolve_ffmpeg_binary_near(std::env::current_exe().ok().as_deref())`. It never panics if `current_exe()` fails.
- `WindowsCapture::start(program: &OsStr, config: &Config, monitor: u32) -> Result<Self, ClipazError>` takes the FFmpeg executable path as a required argument and passes it straight to `start_inner` (existing callers/tests pass `program` explicitly). `WindowsCapture::start` continues using the process-wide `CACHED_ENCODER` (`src/capture/windows.rs`), which assumes one FFmpeg binary per process (guaranteed because `main()` resolves FFmpeg once and reuses that `OsString` across every `Command::Start` and reconnect; tests probing different binaries continue calling `start_inner(..., None)`).
- `missing_ffmpeg_error(program: &OsStr, detail: impl fmt::Display)` includes `program` (formatted via `program.to_string_lossy()`) in the returned `ClipazError::CaptureStart` message while keeping the guidance to place `ffmpeg.exe` next to `clipaz.exe` (or reinstall clipaz).
- `main()` (`src/main.rs`) resolves `let ffmpeg = resolve_ffmpeg_binary();` once at startup and moves it into the `EngineHandle::spawn` closure (`move |settings| start_capture_app(&ffmpeg, settings)`). `start_capture_app(ffmpeg: &OsStr, settings: &Settings)` passes `ffmpeg` to both `WindowsCapture::start(ffmpeg, &config, settings.monitor)` (on Windows) and `FfmpegSaver::with_binary(ffmpeg)` (on both Linux and Windows). Rule 2 ("both capture and saving invoke that exact executable") and the one-binary-per-process assumption therefore hold by construction across starts and reconnects, `resolve_ffmpeg_binary()` has one production caller, and `FfmpegSaver::new()` stays as the `PATH` convenience constructor for tests.

**Tests**
- `sibling_binary_is_preferred_when_file_exists_next_to_exe` (exercises `resolve_sibling_binary` on all platforms)
- `sibling_directory_with_binary_name_falls_back_to_path_name` (exercises `resolve_sibling_binary` on all platforms)
- `missing_sibling_binary_falls_back_to_path_name` (exercises `resolve_sibling_binary` on all platforms)
- `missing_exe_path_falls_back_to_path_name` (exercises `resolve_sibling_binary` on all platforms)
- `resolve_ffmpeg_binary_near_matches_platform_behavior` (prefers sibling `ffmpeg.exe` on Windows; returns `"ffmpeg"` on non-Windows)
- `windows_capture_start_uses_given_program_path` (passes a unique nonexistent sentinel path to `WindowsCapture::start` and asserts the returned `ClipazError::CaptureStart` error message contains that exact sentinel path, failing if `start` hardcodes `"ffmpeg"`)
- `ffmpeg_saver_with_binary_preserves_explicit_path`

---

### Slice 13: Windows packaging (FFmpeg bundle, `AppMutex`, notices, portable `.zip`, and Inno Setup installer)

At the end, running the packaging scripts on Windows produces a verified portable `.zip`, a working per-user Inno Setup installer (protected by `AppMutex` for both upgrade and uninstall), complete third-party license notices, and a verified corresponding FFmpeg source archive, all validated by an automated CI smoke test.

**Tasks**
- [ ] 13.1 Add top-level `MIT` `LICENSE` (and set `license = "MIT"` in `Cargo.toml`), add `packaging/windows/build-ffmpeg-source-archive.sh`, create the permanent FFmpeg mirror release (`ffmpeg-mirror-<date>` in `TovCrowe/clipaz` with `--latest=false --prerelease`), and add `packaging/windows/ffmpeg.json`, `packaging/about.toml`, and `packaging/about.hbs`
- [ ] 13.2 Add `packaging/windows/fetch-ffmpeg.ps1` with SHA-256 verification of both binary and source archives, extraction of `ffmpeg.exe` + `LICENSE.txt` (as `LICENSE-FFMPEG.txt`), `ddagrab` + H.264 encoder checks (`libx264`, `h264_nvenc`, `h264_amf`, `h264_qsv`), and a short `libx264` → MPEG-TS → `.mp4` encode test
- [ ] 13.3 Add `pub mod app_mutex;` in `src/lib.rs` (`src/app_mutex.rs`, called early in `src/main.rs`) using `windows-sys` (`Win32_Foundation`, `Win32_Security`, `Win32_System_Threading`) with minimal `unsafe` and `// SAFETY:` comments
- [ ] 13.4 Add `packaging/windows/clipaz.iss` (Inno Setup 6 script with `AppMutex` + `CloseApplications=yes`) and `packaging/windows/package.ps1` (`cargo-about` + `ffmpeg.json` notices + portable `.zip` + setup `.exe` + mirrored source archive + `SHA256SUMS.txt`)
- [ ] 13.5 Add `.github/workflows/package-windows.yml` (path-filtered `pull_request` + `workflow_call` reusable workflow on `windows-latest`) running notice marker checks and the automated live-`clipaz.exe` mutex-abort and install/upgrade/uninstall smoke test

**Spec**

`LICENSE`, `packaging/windows/build-ffmpeg-source-archive.sh`, `packaging/windows/ffmpeg.json`, and `packaging/about.{toml,hbs}`
- Top-level `LICENSE` uses the **MIT** license for `clipaz` (`Cargo.toml` sets `license = "MIT"`), and is included in every Windows bundle so Slice 13's packaging and smoke test are self-contained.
- `ffmpeg.json` pins a **GPLv3** (`win64-gpl`) static Windows `x64` build (`>= 7.1`) from `BtbN/FFmpeg-Builds` (chosen because `BtbN/FFmpeg-Builds` publishes its complete build scripts and dependency downloads, and `win64-gpl` includes `libx264` required by `FALLBACK_ENCODER` in `src/capture/windows.rs`).
- `packaging/windows/build-ffmpeg-source-archive.sh` builds the corresponding GPLv3 source archive from pinned commits (requires Docker; run by a maintainer when pinning or updating FFmpeg, not during PR CI):
  - Checks out `BtbN/FFmpeg-Builds` at `btbn_commit` and invokes BtbN's `download.sh` with `GITHUB_REPOSITORY=BtbN/FFmpeg-Builds` (so Docker pulls `ghcr.io/btbn/ffmpeg-builds/base` rather than failing on an anonymous `ghcr.io/tovcrowe/clipaz/base` lookup).
  - Because `download.sh` downloads sources for every platform and variant (including nonfree-only `fdk-aac`), the script filters the downloaded sources to retain only the stages where `ffbuild_enabled` passes for `win64 gpl` (excluding nonfree-only dependencies while keeping the actual source of every library statically linked into `win64-gpl`, including `x264`).
  - Extracts `SCRIPT_REPO` and `SCRIPT_COMMIT` from BtbN's `scripts.d` for each enabled `win64 gpl` stage and writes that library manifest into `packaging/windows/ffmpeg.json`'s `libraries` array (`[{ name, repo, commit }]`).
  - Checks out FFmpeg at `ffmpeg_commit` and packages BtbN's build scripts, the FFmpeg source, and the filtered `win64 gpl` library sources into `ffmpeg-<ffmpeg-version>-source.tar.gz` (note: because `download.sh` runs in a floating base image and writes tarballs without normalized timestamps, the archive is built from pinned commits and then pinned by exact SHA-256 once uploaded to the mirror).
- Because BtbN's own release URLs expire, both the pinned BtbN `win64-gpl` binary archive and the `ffmpeg-<ffmpeg-version>-source.tar.gz` archive built by `build-ffmpeg-source-archive.sh` are uploaded to a permanent non-app release in `TovCrowe/clipaz` (`ffmpeg-mirror-<date>`, created via `gh release create --latest=false --prerelease` so it never hijacks GitHub's "Latest" release link in `README.md` and is excluded from default release-notes ranges).
- `ffmpeg.json` stores `version`, `ffmpeg_commit`, `btbn_commit`, `url`, `sha256`, `source_archive_filename` (e.g. `ffmpeg-<ffmpeg-version>-source.tar.gz`), `source_archive_url`, `source_archive_sha256`, `libraries` (`[{ name, repo, commit }]`), and `license` (`"GPL-3.0"`). Never use a floating `latest` URL or an expiring upstream URL directly.
- `packaging/about.toml` and `packaging/about.hbs` configure `cargo-about` to generate the Rust crate and `egui` font portion of `THIRD-PARTY-NOTICES.txt`:
  - All statically linked Rust crate licenses from `Cargo.lock` (MIT, BSD, Apache-2.0, etc.), rendered with triple-brace `{{{text}}}` in `packaging/about.hbs` so license text is not HTML-escaped.
  - Notices for all `egui` (`epaint_default_fonts`) embedded fonts: `Ubuntu-Light`, `NotoEmoji-Regular` (`OFL`), `emoji-icon-font`, and the verbatim `fonts/Hack-Regular.txt` license text (Source Foundry + Bitstream Vera), included explicitly in `packaging/about.hbs` because `cargo-about` omits `Hack-Regular.txt` even under `--fail`.
  - The FFmpeg GPLv3 redistribution section (version, `ffmpeg_commit`, `btbn_commit`, `license`, `source_archive_url`, and all `{ name, repo, commit }` entries from `libraries`) is **not** hardcoded in `about.hbs`; `package.ps1` appends it dynamically from `packaging/windows/ffmpeg.json` so it stays in sync on every FFmpeg update.

`packaging/windows/fetch-ffmpeg.ps1`
- Reads `ffmpeg.json` and downloads both the binary archive and the corresponding source archive from the permanent mirror into a staging/cache directory (reusing a cached file only if its SHA-256 matches).
- Fails with a non-zero exit code if either computed SHA-256 differs from `ffmpeg.json`.
- Extracts `ffmpeg.exe` and BtbN's `LICENSE.txt` (renamed to `LICENSE-FFMPEG.txt`) to the output staging directory, and stages the verified corresponding source archive (`ffmpeg-<ffmpeg-version>-source.tar.gz`).
- Runs `ffmpeg.exe -hide_banner -filters` and fails if `ddagrab` is not present.
- Runs `ffmpeg.exe -hide_banner -encoders` and fails if any of `libx264`, `h264_nvenc`, `h264_amf`, or `h264_qsv` is missing.
- Runs a short end-to-end encode smoke test with the bundled `ffmpeg.exe`: encodes a brief synthetic `lavfi` `color` source with `libx264` to MPEG-TS, remuxes it with `-c copy` into a temporary `.mp4`, and fails if either command exits non-zero or produces an empty `.mp4`.

`src/app_mutex.rs`, `src/lib.rs`, and `src/main.rs`
- Exported as `pub mod app_mutex;` in `src/lib.rs` with `pub const APP_MUTEX_NAME: &str = "Local\\clipaz-running";` (session-local so non-admin per-user installs work without `SeCreateGlobalPrivilege`), `pub fn encode_utf16_null(value: &str) -> Vec<u16>`, and `pub fn acquire_app_mutex()` — keeping all cross-platform items `pub` so Linux CI builds cleanly with zero `dead_code` warnings under `cargo clippy --all-targets -- -D warnings`.
- On Windows, `acquire_app_mutex()` (called at the start of `main()`, before starting capture or opening the GUI window) invokes `CreateMutexW(ptr::null(), 0, wide.as_ptr())` via an internal `#[cfg(windows)]` helper and intentionally keeps the handle open for the lifetime of the process (never closing it in `Drop`, matching Inno Setup's `AppMutex` guidance so the mutex exists until the OS fully terminates the process and avoids a second `unsafe` FFI call). On non-Windows, `acquire_app_mutex()` is a no-op.
- The single `unsafe` block calling `CreateMutexW` is minimal and carries a `// SAFETY:` comment justifying pointer validity and null-termination. If `CreateMutexW` returns a null handle, log a warning and continue (never panic).

`packaging/windows/clipaz.iss`
- Stable `AppId` GUID (never changed across releases so upgrades replace in place cleanly).
- `AppVersion` passed in via `/DAppVersion=<version>` from `package.ps1` (single source of truth: `Cargo.toml`).
- `PrivilegesRequired=lowest` (per-user install into `{autopf}\clipaz`, i.e. `%LOCALAPPDATA%\Programs\clipaz`, with no UAC admin prompt).
- `ArchitecturesAllowed=x64compatible` and `ArchitecturesInstallIn64BitMode=x64compatible`.
- `AppMutex=Local\clipaz-running` (exact match with `APP_MUTEX_NAME` in `src/app_mutex.rs`) and `CloseApplications=yes`: Setup checks `AppMutex` at startup before the files-in-use check runs, so interactive upgrades and uninstalls prompt the user to close `clipaz` and click OK (closing `clipaz` cleanly terminates its windowless `ffmpeg.exe` child), while silent upgrades/uninstalls (`/VERYSILENT`) abort with a non-zero exit code if `clipaz` is running. `CloseApplications=yes` remains as a secondary safeguard for any other process holding files in `{app}`.
- `Compression=lzma2/ultra64` and `SolidCompression=yes`.
- Installs all 5 bundle files: `clipaz.exe`, `ffmpeg.exe`, `LICENSE`, `LICENSE-FFMPEG.txt`, `THIRD-PARTY-NOTICES.txt`.
- Creates a Start Menu shortcut (`clipaz`) and an optional Desktop shortcut task (`unchecked` by default).
- Finish page includes a `Launch clipaz` checkbox (`postinstall skipifsilent nowait`).
- Uninstaller removes only the installed files and shortcuts — never `<Videos>\clipaz` or saved `eframe` settings.

`packaging/windows/package.ps1`
- Reads version from `Cargo.toml` (or accepts `-Version` and verifies it matches `Cargo.toml`).
- Runs `cargo about generate --fail --locked -c packaging/about.toml packaging/about.hbs` (failing non-zero if any crate license is missing or unrecognized) and appends the FFmpeg GPLv3 redistribution and `libraries` manifest section read directly from `packaging/windows/ffmpeg.json` to produce the staged `THIRD-PARTY-NOTICES.txt`.
- Produces in `dist/`:
  - `clipaz-<version>-windows-x64-portable.zip` (containing a single root directory `clipaz-<version>-windows-x64/` with all 5 bundle files: `clipaz.exe`, `ffmpeg.exe`, `LICENSE`, `LICENSE-FFMPEG.txt`, `THIRD-PARTY-NOTICES.txt`).
  - `clipaz-<version>-windows-x64-setup.exe` compiled with `ISCC.exe`.
  - `ffmpeg-<ffmpeg-version>-source.tar.gz` (the verified corresponding FFmpeg GPLv3 source archive staged by `fetch-ffmpeg.ps1`).
  - `SHA256SUMS.txt` containing lowercase SHA-256 hashes for all three downloadable archives (`setup.exe`, `portable.zip`, and `ffmpeg-<ffmpeg-version>-source.tar.gz`).

**CI Workflow & Smoke Test (`.github/workflows/package-windows.yml`, `windows-latest`)**
- Runs with `permissions: { contents: read }` on `pull_request` when any of `packaging/**`, `Cargo.toml`, `Cargo.lock`, `LICENSE`, `src/app_mutex.rs`, `src/ffmpeg.rs`, `src/main.rs`, `.cargo/config.toml`, or `.github/workflows/package-windows.yml` changes, and exposes `workflow_call` so `release.yml` reuses it directly.
- Installs a pinned version of `cargo-about`, builds `cargo build --release --locked`, runs `fetch-ffmpeg.ps1`, and runs `package.ps1`.
- Verifies `SHA256SUMS.txt` matches `setup.exe`, `portable.zip`, and `ffmpeg-<ffmpeg-version>-source.tar.gz`.
- Extracts the portable `.zip` and confirms all 5 expected files (`clipaz.exe`, `ffmpeg.exe`, `LICENSE`, `LICENSE-FFMPEG.txt`, `THIRD-PARTY-NOTICES.txt`) exist and are non-empty inside the versioned root folder.
- **Notice content check:** asserts the packaged `THIRD-PARTY-NOTICES.txt` contains marker strings for every embedded `egui` font (`Ubuntu Font Licence`, `Source Foundry`, `Bitstream`, `SIL Open Font License`, `emoji-icon-font`) as well as the pinned FFmpeg `version`, `ffmpeg_commit`, `source_archive_url`, and `x264` library entry from `packaging/windows/ffmpeg.json`.
- Plants sentinel files in `<Videos>\clipaz` and the `eframe` settings directory (`%APPDATA%\clipaz\data`) before installing.
- Invokes `clipaz-<version>-windows-x64-setup.exe` via `Start-Process -Wait -PassThru` with `/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /DIR=<temp>\clipaz-install` and asserts exit code `0`.
- Verifies all 5 bundled files, `unins000.exe`, and the Start Menu shortcut exist.
- **Live `clipaz.exe` `AppMutex` check:** launches the installed `clipaz.exe` (`Start-Process -PassThru`) inside a `try { ... } finally { ... }` block, polls (bounded timeout) via `[System.Threading.Mutex]::TryOpenExisting('Local\clipaz-running', ...)` (disposing the handle immediately upon opening so PowerShell itself never holds the mutex) until `clipaz.exe` creates `Local\clipaz-running`; while `clipaz.exe` is alive, invokes both `setup.exe /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /DIR=<temp>\clipaz-install` and `unins000.exe /VERYSILENT /SUPPRESSMSGBOXES /NORESTART` via `Start-Process -Wait -PassThru` and asserts both exit **non-zero** (and `clipaz.exe` remains installed); in `finally`, enumerates all descendant PIDs of `$proc.Id` (including any child `ffmpeg.exe`) before terminating the process tree (`taskkill /T /F /PID $proc.Id`), then waits (with a bounded timeout) for **all** recorded PIDs to exit and for `Local\clipaz-running` to disappear before proceeding.
- Invokes the installer a **second time** into the same directory via `Start-Process -Wait -PassThru` (asserting exit code `0`) to exercise in-place upgrade, and asserts there is exactly **one** uninstall entry matching `clipaz`'s `AppId` under `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall`.
- Invokes `unins000.exe` via `Start-Process -Wait -PassThru` with `/VERYSILENT /SUPPRESSMSGBOXES /NORESTART` (asserting exit code `0`), polls briefly (with a bounded timeout) for removal of all installed files and the Start Menu shortcut, and asserts both sentinel files in `<Videos>\clipaz` and `%APPDATA%\clipaz\data` survive untouched.
- Uploads `dist/*` as a workflow artifact (for inspection on PRs and consumption by `release.yml`'s `publish` job).

**Tests**
- `app_mutex_name_encodes_as_null_terminated_utf16` (all platforms)
- `app_mutex_name_matches_inno_setup_script` (all platforms: reads `packaging/windows/clipaz.iss` and asserts `AppMutex=` equals `APP_MUTEX_NAME`)
- `create_named_mutex_creates_observable_mutex` (Windows: creates a unique test mutex via the internal helper and asserts the handle is valid and observable as already existing while the process is alive)

**Check on a Windows PC**
- [ ] Double-clicking `clipaz-<version>-windows-x64-setup.exe` installs without a UAC admin prompt
- [ ] Launching from the Start Menu records immediately and saves a playable `.mp4` on `Ctrl+F10` even on a PC with no FFmpeg installed (and on a PC with an older FFmpeg on `PATH`)
- [ ] Running the installer a second time **while `clipaz` is actively recording** detects the running app via `AppMutex` and prompts the user to close it; once the user closes `clipaz` (confirming its windowless `ffmpeg.exe` child exits too) and clicks OK, it upgrades cleanly in place without duplicate Add/Remove Programs entries
- [ ] Uninstalling via Windows Installed Apps **while `clipaz` is actively recording** detects the running app via `AppMutex` and prompts the user to close it; once closed and OK is clicked, it removes all installed files and shortcuts cleanly (with no lingering `clipaz.exe` or `ffmpeg.exe`) while leaving saved clips in `<Videos>\clipaz` and saved `eframe` settings intact
- [ ] Extracting the portable `.zip` and double-clicking `clipaz.exe` works with no install

---

### Slice 14: Automated GitHub Releases and v0.3.0

At the end, pushing a `v0.3.0` tag builds, verifies, and publishes the Windows installer, portable `.zip`, corresponding FFmpeg source archive, and `SHA256SUMS.txt` directly to GitHub Releases.

**Tasks**
- [ ] 14.1 Add `.github/workflows/release.yml` triggered on `v*` tag pushes and `workflow_dispatch` (strict dry-run mode that uploads workflow artifacts without publishing a release)
- [ ] 14.2 Enforce tag-to-`Cargo.toml` version matching, `--locked` Cargo builds/checks, prerelease tag handling, `--notes-start-tag` scoping against prior `v*` git tags, and minimal workflow permissions (`contents: read` on build/test jobs, `contents: write` only on the publish job)
- [ ] 14.3 Update `README.md` for the Windows installer and portable `.zip` (removing "FFmpeg is a separate download" from known limits), bump `Cargo.toml` and `Cargo.lock` to `0.3.0`, and tag the v0.2 completion commit on `main` as `v0.2.0` before pushing `v0.3.0`

**Spec**
- `release.yml` has three jobs:
  1. `verify`: checks out code; on tag pushes (`github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')`) verifies `github.ref_name == "v<Cargo.toml version>"`; runs `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, and `cargo test --locked` on both `ubuntu-latest` and `windows-latest`.
  2. `package-windows` (needs `verify`): calls `.github/workflows/package-windows.yml`, which builds `cargo build --release --locked`, runs `fetch-ffmpeg.ps1`, runs `package.ps1`, runs the silent live-`clipaz.exe` mutex-abort and install/upgrade/uninstall smoke test, and uploads `dist/*` as a workflow artifact.
  3. `publish` (needs `package-windows`, runs only on `github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')`, `permissions: { contents: write }`): downloads the artifact, queries `gh api repos/$GITHUB_REPOSITORY/tags --paginate` to find the most recent prior `v*` **git tag** (excluding `$GITHUB_REF_NAME` and any non-`v*` tags such as `ffmpeg-mirror-*`, ordered by version), and creates a GitHub Release via `gh release create "$GITHUB_REF_NAME" --repo "$GITHUB_REPOSITORY" --generate-notes` (passing `--notes-start-tag "$PREV_V_TAG"` whenever a prior `v*` tag exists — including `v0.2.0` for the first `v0.3.0` release — so release notes never start from an `ffmpeg-mirror-*` tag, and `--prerelease` whenever the version contains `-`, e.g. `v0.4.0-rc.1`), attaching all 4 required release assets: `clipaz-<version>-windows-x64-setup.exe`, `clipaz-<version>-windows-x64-portable.zip`, `ffmpeg-<ffmpeg-version>-source.tar.gz` (mirrored from `ffmpeg-mirror-<date>` in `TovCrowe/clipaz`), and `SHA256SUMS.txt`. Gating on `github.event_name == 'push'` guarantees `workflow_dispatch` remains a dry run even if manually dispatched against a tag ref.
- Existing `.github/workflows/rust.yml` stays fast on every push/PR; Windows packaging CI runs automatically on packaging-related PRs via `.github/workflows/package-windows.yml` and on `release.yml` runs.
- `README.md` leads the Windows section with downloading the installer from GitHub Releases (no separate FFmpeg setup), followed by the portable `.zip` option and building from source.

**Check**
- [ ] Running `release.yml` via `workflow_dispatch` (including against a tag ref) succeeds as a dry run, produces downloadable `setup.exe`, `portable.zip`, `ffmpeg-<ffmpeg-version>-source.tar.gz`, and `SHA256SUMS.txt` artifacts, and does not create a GitHub Release
- [ ] Tag `v0.2.0` points to the v0.2 completion commit on `main`, and pushing tag `v0.3.0` creates the GitHub Release with release notes scoped from `v0.2.0..v0.3.0` and all 4 assets attached with valid checksums

## 5. Known limits

Accepted for v0.3 and listed in the README:
- No audio.
- Changing any setting except the hotkey, or Windows interrupting capture, empties the buffer.
- Only monitors attached to the main graphics adapter can be recorded.
- On Linux, the screen picker opens on every launch.
- Windows installer and executable are not code-signed yet (Windows SmartScreen shows a one-time prompt on first run).
