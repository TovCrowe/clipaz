# clipaz v0.3: Windows Installer and Releases

> **Status:** Active. Follows [v0.2](SDD-v0.2.md) (slices 7–11, merged).

v0.2 works on Windows, but users have to download `clipaz.exe` from CI artifacts and install FFmpeg separately. v0.3 packages `clipaz.exe` and a pinned `ffmpeg.exe` into a one-click Windows installer and a portable `.zip`, published on GitHub Releases.

**Done means:** someone on a fresh Windows 10/11 PC downloads `clipaz-0.3.0-windows-x64-setup.exe` from GitHub Releases, double-clicks it (no admin prompt, no separate FFmpeg install), launches `clipaz` from the Start Menu, presses `Ctrl+F10`, and gets a playable `.mp4` clip in their Videos folder.

## 1. Scope

**In**
- Explicit, deterministic lookup that prefers `ffmpeg.exe` beside `clipaz.exe` over `PATH` for both capture and saving on Windows.
- A pinned, SHA-256-verified Windows `x64` GPL static FFmpeg (>= 7.1, with `ddagrab` and H.264 encoders `libx264`, `h264_nvenc`, `h264_amf`, and `h264_qsv`) bundled with its license and source notices.
- Per-user Inno Setup Windows installer (`clipaz-<version>-windows-x64-setup.exe`): no UAC prompt, Start Menu shortcut, optional Desktop shortcut, `AppMutex`-protected clean upgrades and uninstalls, and clean in-place upgrades.
- Portable archive (`clipaz-<version>-windows-x64-portable.zip`) with the same bundled files.
- Automated tag-triggered GitHub Release workflow (`v*` tag pushes) publishing the installer, portable `.zip`, and `SHA256SUMS.txt`.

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
                      │    ├─ fetch-ffmpeg.ps1 (pinned GPL URL + SHA-256 + ddagrab/encoders + encode test)
                      │    ├─ package.ps1
                      │    │    ├─ clipaz-0.3.0-windows-x64-portable.zip
                      │    │    ├─ clipaz-0.3.0-windows-x64-setup.exe (Inno Setup 6)
                      │    │    └─ SHA256SUMS.txt
                      │    └─ smoke test: sentinel data → install × 2 (upgrade) → verify → uninstall → verify cleanup & data survival
                      └─ publish GitHub Release with assets (tag push only)
```

**Files**

| File | Change |
|---|---|
| `src/ffmpeg.rs` | New: shared `resolve_sibling_binary`, `resolve_ffmpeg_binary_near`, and `resolve_ffmpeg_binary` helpers (bundled sibling `ffmpeg.exe` before `PATH` on Windows; `ffmpeg` on Linux) |
| `src/capture/windows.rs`, `src/saver.rs`, `src/lib.rs` | Wire `WindowsCapture` and `FfmpegSaver` to `resolve_ffmpeg_binary` through testable seams so capture and saving always run the same FFmpeg |
| `src/app_mutex.rs`, `src/main.rs` | New: Windows-only named `AppMutex` RAII guard (`CreateMutexW` / `CloseHandle` via `windows-sys`) held for the app lifetime so Inno Setup detects running instances during both upgrade and uninstall |
| `packaging/windows/ffmpeg.json` | New: pinned GPL FFmpeg version, upstream FFmpeg commit, permanent archive URL, SHA-256, FFmpeg source URL, build-script/library-version source URL, and license |
| `packaging/windows/THIRD-PARTY-NOTICES.txt` | New: FFmpeg version/commit, bundled library versions, build-script source link, and GPL corresponding-source notice |
| `packaging/windows/fetch-ffmpeg.ps1` | New: downloads, verifies SHA-256, extracts `ffmpeg.exe` + license, checks `ddagrab` + H.264 encoders (`libx264`, `h264_nvenc`, `h264_amf`, `h264_qsv`), and runs a short `libx264` → MPEG-TS → `.mp4` encode smoke test |
| `packaging/windows/clipaz.iss` | New: Inno Setup 6 installer script (per-user, LZMA2, `AppMutex` + `CloseApplications=yes`, Start Menu + optional Desktop shortcut, clean upgrade/uninstall) |
| `packaging/windows/package.ps1` | New: stages the bundle, creates the portable `.zip`, runs `ISCC.exe`, and writes `SHA256SUMS.txt` |
| `.github/workflows/package-windows.yml` | New: path-filtered `pull_request` + `workflow_call` reusable workflow that builds, packages, and runs the Windows install/upgrade/uninstall smoke test |
| `.github/workflows/release.yml` | New: verifies, calls `package-windows.yml`, and publishes Windows release assets on `v*` tag pushes (plus `workflow_dispatch` dry run) |
| `LICENSE`, `README.md`, `Cargo.toml`, `Cargo.lock`, `.gemini/thermo-nuclear-review.md` | Add repository `LICENSE`, document the installer/portable release, enable `windows-sys` mutex features, bump `Cargo.toml` + `Cargo.lock` to `0.3.0`, and point review rubric at `SDD-v0.3.md` |

**New Rust dependencies:** no new crates. Enable `Win32_Foundation` and `Win32_System_Threading` features on the existing Windows-only `windows-sys` dependency for the `AppMutex` guard. Inno Setup 6 is pre-installed on GitHub Actions `windows-latest`.

## 3. Rules

The hard invariants in [the review rubric](../.gemini/thermo-nuclear-review.md) and [the v0.2 rules](SDD-v0.2.md#3-rules) still apply. v0.3 adds three:

1. **No unverified binaries:** FFmpeg is always fetched from a pinned permanent versioned URL and verified against a committed SHA-256 checksum before packaging.
2. **Bundled FFmpeg wins:** when `ffmpeg.exe` sits beside `clipaz.exe`, both capture and saving must invoke that exact executable, never an older or broken `ffmpeg` on `PATH`.
3. **Uninstalling never deletes user data:** uninstalling `clipaz` removes installed program files and shortcuts only; saved clips in `<Videos>\clipaz` and saved settings are never touched.

Each slice is one branch and one PR, written test-first where Rust code changes, and leaves a working app.

## 4. Slices

### Slice 12: Explicit bundled FFmpeg lookup

This slice intentionally replaces the v0.2 decision ([`docs/SDD-v0.2.md`](SDD-v0.2.md#slice-7-windows-capture) relied on Rust `std::process::Command` currently searching the application directory before `PATH` on Windows). Because `std` does not guarantee that search order as a stability contract, resolving an explicit path beside `clipaz.exe` hardens lookup against future `std` or environment changes and makes sibling preference directly testable.

**Tasks**
- [ ] 12.1 Add `src/ffmpeg.rs` with `resolve_sibling_binary(exe_path: Option<&Path>, binary_name: &str, fallback: &str) -> OsString`, `resolve_ffmpeg_binary_near(exe_path: Option<&Path>) -> OsString`, and `resolve_ffmpeg_binary() -> OsString`
- [ ] 12.2 Wire `WindowsCapture::start` and `FfmpegSaver::new` to use `resolve_ffmpeg_binary()` through testable seams
- [ ] 12.3 Point `.gemini/thermo-nuclear-review.md` at `docs/SDD-v0.3.md`

**Spec**
- `resolve_sibling_binary(exe_path: Option<&Path>, binary_name: &str, fallback: &str) -> OsString` takes an injected executable path (deterministic for a given path and filesystem state) and is compiled unconditionally on all platforms:
  - If `exe_path` has a parent directory containing an existing file named `binary_name` (checked via `is_file()`, not `exists()`, so a directory with that name is ignored), return that full path; otherwise return `OsString::from(fallback)`.
- `resolve_ffmpeg_binary_near(exe_path: Option<&Path>) -> OsString` is compiled on all platforms and dispatches via `if cfg!(windows)`:
  - When `cfg!(windows)` is true, calls `resolve_sibling_binary(exe_path, "ffmpeg.exe", "ffmpeg")`.
  - Otherwise returns `OsString::from("ffmpeg")`.
  - Using `if cfg!(windows)` instead of a `#[cfg]` split ensures `exe_path` and `resolve_sibling_binary` are always type-checked and used on Linux, avoiding unused-parameter and dead-code errors under `cargo clippy --all-targets -- -D warnings`.
- `resolve_ffmpeg_binary() -> OsString` calls `resolve_ffmpeg_binary_near(std::env::current_exe().ok().as_deref())`. It never panics if `current_exe()` fails.
- `WindowsCapture::start` obtains its program path via a testable internal seam `WindowsCapture::default_program_near(exe_path: Option<&Path>) -> OsString` (which calls `resolve_ffmpeg_binary_near(exe_path)`), invoked with `std::env::current_exe().ok().as_deref()`. If `ffmpeg` cannot be run, the error message still instructs placing `ffmpeg.exe` next to `clipaz.exe` (or reinstalling clipaz).
- `FfmpegSaver::new()` delegates to a testable internal seam `FfmpegSaver::from_exe_path(exe_path: Option<&Path>) -> Self` (which calls `Self::with_binary(resolve_ffmpeg_binary_near(exe_path))`), invoked with `std::env::current_exe().ok().as_deref()`, while `FfmpegSaver::with_binary(...)` continues to honor explicit caller-provided paths untouched.

**Tests**
- `sibling_binary_is_preferred_when_file_exists_next_to_exe` (exercises `resolve_sibling_binary` on all platforms)
- `sibling_directory_with_binary_name_falls_back_to_path_name` (exercises `resolve_sibling_binary` on all platforms)
- `missing_sibling_binary_falls_back_to_path_name` (exercises `resolve_sibling_binary` on all platforms)
- `missing_exe_path_falls_back_to_path_name` (exercises `resolve_sibling_binary` on all platforms)
- `resolve_ffmpeg_binary_near_matches_platform_behavior` (prefers sibling `ffmpeg.exe` on Windows; returns `"ffmpeg"` on non-Windows)
- `ffmpeg_saver_new_uses_resolved_ffmpeg_binary` (verifies `FfmpegSaver::new()` and `FfmpegSaver::from_exe_path(...)` resolve via `resolve_ffmpeg_binary_near` instead of hardcoding `"ffmpeg"`)
- `ffmpeg_saver_with_binary_preserves_explicit_path`
- `windows_capture_default_program_uses_resolved_ffmpeg_binary` (verifies `WindowsCapture::default_program_near(...)` resolves via `resolve_ffmpeg_binary_near` instead of hardcoding `"ffmpeg"`)

---

### Slice 13: Windows packaging (FFmpeg bundle, `AppMutex`, portable `.zip`, and Inno Setup installer)

At the end, running the packaging scripts on Windows produces a verified portable `.zip` and a working per-user Inno Setup installer (protected by `AppMutex` for both upgrade and uninstall), verified by an automated install/upgrade/uninstall smoke test in CI.

**Tasks**
- [ ] 13.1 Add `packaging/windows/ffmpeg.json` (pinned GPL static FFmpeg release >= 7.1, upstream FFmpeg commit, permanent archive URL, SHA-256, source URLs) and `packaging/windows/THIRD-PARTY-NOTICES.txt`
- [ ] 13.2 Add `packaging/windows/fetch-ffmpeg.ps1` with SHA-256 verification, extraction of `ffmpeg.exe` + FFmpeg's `LICENSE`, `ddagrab` + H.264 encoder checks (`libx264`, `h264_nvenc`, `h264_amf`, `h264_qsv`), and a short `libx264` → MPEG-TS → `.mp4` encode test
- [ ] 13.3 Add a Windows-only named `AppMutex` RAII guard (`src/app_mutex.rs`, wired in `src/main.rs`) using `windows-sys` (`Win32_Foundation`, `Win32_System_Threading`) with minimal `unsafe` and `// SAFETY:` comments
- [ ] 13.4 Add `packaging/windows/clipaz.iss` (Inno Setup 6 script with `AppMutex` + `CloseApplications=yes`) and `packaging/windows/package.ps1` (portable `.zip` + setup `.exe` + `SHA256SUMS.txt`)
- [ ] 13.5 Add `.github/workflows/package-windows.yml` (path-filtered `pull_request` + `workflow_call` reusable workflow on `windows-latest`) running the automated install/upgrade/uninstall smoke test

**Spec**

`packaging/windows/ffmpeg.json` and `packaging/windows/THIRD-PARTY-NOTICES.txt`
- `ffmpeg.json` stores pinned `version` (>= 7.1), `ffmpeg_commit`, `url`, `sha256`, `source_url`, `build_source_url` (build scripts and bundled library versions manifest), and `license` (GPL).
- Must pin a **GPL** static Windows `x64` build (required because `FALLBACK_ENCODER` in `src/capture/windows.rs` is `libx264`, which LGPL builds omit) from a permanent numbered release asset (such as `GyanD/codexffmpeg` GitHub Releases `essentials_build` archive) or a project-controlled mirror — never a floating `latest` URL and never an expiring rolling feed (such as BtbN daily/month-end builds).
- `THIRD-PARTY-NOTICES.txt` records the exact FFmpeg version and commit, the build's statically linked library versions (including `libx264`), the build-script source URL, and the GPL redistribution notice. If an upstream source link may expire or be pruned, attach or mirror the matching corresponding source archive alongside the release so GPL source obligations remain met while binaries are offered.

`packaging/windows/fetch-ffmpeg.ps1`
- Reads `ffmpeg.json` and downloads the archive into a staging/cache directory (reusing a cached archive only if its SHA-256 matches).
- Fails with a non-zero exit code if the computed SHA-256 differs from `ffmpeg.json`.
- Extracts `ffmpeg.exe` and the upstream `LICENSE` file (renamed `LICENSE-FFMPEG.txt`) to the output staging directory.
- Runs `ffmpeg.exe -hide_banner -filters` and fails if `ddagrab` is not present.
- Runs `ffmpeg.exe -hide_banner -encoders` and fails if any of `libx264`, `h264_nvenc`, `h264_amf`, or `h264_qsv` is missing.
- Runs a short end-to-end encode smoke test with the bundled `ffmpeg.exe`: encodes a brief synthetic `lavfi` `color` source with `libx264` to MPEG-TS, remuxes it with `-c copy` into a temporary `.mp4`, and fails if either command exits non-zero or produces an empty `.mp4`.

`src/app_mutex.rs` and `src/main.rs`
- Defines the shared mutex name constant `APP_MUTEX_NAME = "Local\\clipaz-running"` (matching `clipaz.iss`; session-local so non-admin per-user installs work without `SeCreateGlobalPrivilege`).
- Provides a cross-platform UTF-16 null-terminated encoding helper (tested on both Linux and Windows) and a Windows-only RAII `AppMutexGuard` that calls `CreateMutexW(ptr::null(), 0, wide.as_ptr())` early in `main()` and releases the handle via `CloseHandle` in `Drop`.
- Each `unsafe` block is minimal and carries a `// SAFETY:` comment justifying pointer validity, null-termination, and handle ownership. If mutex creation fails, log a warning and continue (never panic).

`packaging/windows/clipaz.iss`
- Stable `AppId` GUID (never changed across releases so upgrades replace in place cleanly).
- `AppVersion` passed in via `/DAppVersion=<version>` from `package.ps1` (single source of truth: `Cargo.toml`).
- `PrivilegesRequired=lowest` (per-user install into `{autopf}\clipaz`, i.e. `%LOCALAPPDATA%\Programs\clipaz`, with no UAC admin prompt).
- `ArchitecturesAllowed=x64compatible` and `ArchitecturesInstallIn64BitMode=x64compatible`.
- `AppMutex=Local\clipaz-running` (matches Rust's `APP_MUTEX_NAME`) and `CloseApplications=yes`, so both Setup (install/upgrade) and Uninstall detect a running `clipaz` instance and require/prompt closing it cleanly before touching locked `clipaz.exe` or `ffmpeg.exe` binaries.
- `Compression=lzma2/ultra64` and `SolidCompression=yes`.
- Installs: `clipaz.exe`, `ffmpeg.exe`, `THIRD-PARTY-NOTICES.txt`, `LICENSE-FFMPEG.txt`.
- Creates a Start Menu shortcut (`clipaz`) and an optional Desktop shortcut task (`unchecked` by default).
- Finish page includes a `Launch clipaz` checkbox (`postinstall skipifsilent nowait`).
- Uninstaller removes only the installed files and shortcuts — never `<Videos>\clipaz` or saved `eframe` settings.

`packaging/windows/package.ps1`
- Reads version from `Cargo.toml` (or accepts `-Version` and verifies it matches `Cargo.toml`).
- Produces in `dist/`:
  - `clipaz-<version>-windows-x64-portable.zip` (containing a single root directory `clipaz-<version>-windows-x64/` with `clipaz.exe`, `ffmpeg.exe`, `THIRD-PARTY-NOTICES.txt`, `LICENSE-FFMPEG.txt`).
  - `clipaz-<version>-windows-x64-setup.exe` compiled with `ISCC.exe`.
  - `SHA256SUMS.txt` containing lowercase SHA-256 hashes for both artifacts.

**CI Workflow & Smoke Test (`.github/workflows/package-windows.yml`, `windows-latest`)**
- Runs with `permissions: { contents: read }` on `pull_request` when `packaging/**`, `Cargo.toml`, `Cargo.lock`, `src/app_mutex.rs`, or `.github/workflows/package-windows.yml` changes, and exposes `workflow_call` so `release.yml` reuses it directly.
- Builds `cargo build --release --locked`, runs `fetch-ffmpeg.ps1`, and runs `package.ps1`.
- Verifies `SHA256SUMS.txt` matches both files.
- Extracts the portable `.zip` and confirms all 4 expected files exist inside the versioned root folder.
- Plants sentinel files in `<Videos>\clipaz` and the `eframe` settings directory (`%APPDATA%\clipaz\data`) before installing.
- Invokes `clipaz-<version>-windows-x64-setup.exe` via `Start-Process -Wait -PassThru` with `/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /DIR=<temp>\clipaz-install` and asserts exit code `0`.
- Verifies `clipaz.exe`, `ffmpeg.exe`, `THIRD-PARTY-NOTICES.txt`, `LICENSE-FFMPEG.txt`, `unins000.exe`, and the Start Menu shortcut exist.
- Invokes the installer a **second time** into the same directory via `Start-Process -Wait -PassThru` (asserting exit code `0`) to exercise in-place upgrade, and asserts there is exactly **one** uninstall entry matching `clipaz`'s `AppId` under `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall`.
- Invokes `unins000.exe` via `Start-Process -Wait -PassThru` with `/VERYSILENT /SUPPRESSMSGBOXES /NORESTART` (asserting exit code `0`), polls briefly (with a bounded timeout) for removal of the installed binaries and Start Menu shortcut, and asserts both sentinel files in `<Videos>\clipaz` and `%APPDATA%\clipaz\data` survive untouched.
- Uploads `dist/*` as a workflow artifact (for inspection on PRs and consumption by `release.yml`'s `publish` job).

**Tests**
- `app_mutex_name_encodes_as_null_terminated_utf16` (all platforms)
- `app_mutex_guard_creates_and_releases_named_mutex` (Windows)

**Check on a Windows PC**
- [ ] Double-clicking `clipaz-<version>-windows-x64-setup.exe` installs without a UAC admin prompt
- [ ] Launching from the Start Menu records immediately and saves a playable `.mp4` on `Ctrl+F10` even on a PC with no FFmpeg installed (and on a PC with an older FFmpeg on `PATH`)
- [ ] Running the installer a second time **while `clipaz` is actively recording** detects the running app (via `AppMutex`), ensures both `clipaz.exe` and its windowless `ffmpeg.exe` child close cleanly, and upgrades in place without duplicate Add/Remove Programs entries
- [ ] Uninstalling via Windows Installed Apps **while `clipaz` is actively recording** detects the running app (via `AppMutex`), prompts to close it, and once closed removes the app and shortcuts cleanly (with no lingering `clipaz.exe` or `ffmpeg.exe`) while leaving saved clips in `<Videos>\clipaz` and saved `eframe` settings intact
- [ ] Extracting the portable `.zip` and double-clicking `clipaz.exe` works with no install

---

### Slice 14: Automated GitHub Releases and v0.3.0

At the end, pushing a `v0.3.0` tag builds, verifies, and publishes the Windows installer and portable `.zip` directly to GitHub Releases.

**Tasks**
- [ ] 14.1 Add `.github/workflows/release.yml` triggered on `v*` tag pushes and `workflow_dispatch` (strict dry-run mode that uploads workflow artifacts without publishing a release)
- [ ] 14.2 Enforce tag-to-`Cargo.toml` version matching, `--locked` Cargo builds/checks, prerelease tag handling, and minimal workflow permissions (`contents: read` on build/test jobs, `contents: write` only on the publish job)
- [ ] 14.3 Add a repository `LICENSE` file, update `README.md` for the Windows installer and portable `.zip` (removing "FFmpeg is a separate download" from known limits), and bump `Cargo.toml` and `Cargo.lock` to `0.3.0`

**Spec**
- `release.yml` has three jobs:
  1. `verify`: checks out code; on tag pushes (`github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')`) verifies `github.ref_name == "v<Cargo.toml version>"`; runs `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, and `cargo test --locked` on both `ubuntu-latest` and `windows-latest`.
  2. `package-windows` (needs `verify`): calls `.github/workflows/package-windows.yml`, which builds `cargo build --release --locked`, runs `fetch-ffmpeg.ps1`, runs `package.ps1`, runs the silent install/upgrade/uninstall smoke test, and uploads `dist/*` as a workflow artifact.
  3. `publish` (needs `package-windows`, runs only on `github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')`, `permissions: { contents: write }`): downloads the artifact and creates a GitHub Release via `gh release create "$GITHUB_REF_NAME" --repo "$GITHUB_REPOSITORY" --generate-notes` (passing `--prerelease` whenever the version contains `-`, e.g. `v0.4.0-rc.1`), attaching `clipaz-<version>-windows-x64-setup.exe`, `clipaz-<version>-windows-x64-portable.zip`, and `SHA256SUMS.txt`. Gating on `github.event_name == 'push'` guarantees `workflow_dispatch` remains a dry run even if manually dispatched against a tag ref.
- Existing `.github/workflows/rust.yml` stays fast on every push/PR; Windows packaging CI runs automatically on packaging-related PRs via `.github/workflows/package-windows.yml` and on `release.yml` runs.
- A top-level repository `LICENSE` file is added before publishing any release binaries (while keeping `LICENSE-FFMPEG.txt` and `THIRD-PARTY-NOTICES.txt` in every Windows bundle for FFmpeg's GPL terms).
- `README.md` leads the Windows section with downloading the installer from GitHub Releases (no separate FFmpeg setup), followed by the portable `.zip` option and building from source.

**Check**
- [ ] Running `release.yml` via `workflow_dispatch` (including against a tag ref) succeeds as a dry run, produces downloadable `setup.exe`, `portable.zip`, and `SHA256SUMS.txt` artifacts, and does not create a GitHub Release
- [ ] Pushing tag `v0.3.0` creates the GitHub Release with all three assets attached and valid checksums

## 5. Known limits

Accepted for v0.3 and listed in the README:
- No audio.
- Changing any setting except the hotkey, or Windows interrupting capture, empties the buffer.
- Only monitors attached to the main graphics adapter can be recorded.
- On Linux, the screen picker opens on every launch.
- Windows installer and executable are not code-signed yet (Windows SmartScreen shows a one-time prompt on first run).
