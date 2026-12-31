# clipaz v0.3: Windows Installer and Releases

> **Status:** Active. Follows v0.2 (slices 7–11, merged).

v0.2 works on Windows, but users have to download `clipaz.exe` from CI artifacts and install FFmpeg separately. v0.3 packages `clipaz.exe` and a pinned `ffmpeg.exe` into a one-click Windows installer and a portable `.zip`, published on GitHub Releases.

**Done means:** someone on a fresh Windows 10/11 PC downloads `clipaz-0.3.0-windows-x64-setup.exe` from GitHub Releases, double-clicks it (no admin prompt, no separate FFmpeg install), launches `clipaz` from the Start Menu, presses `Ctrl+F10`, and gets a playable `.mp4` clip in their Videos folder.

## 1. Scope

**In**
- Deterministic lookup that prefers `ffmpeg.exe` beside `clipaz.exe` over `PATH` for both capture and saving on Windows.
- A pinned, SHA-256-verified Windows `x64` FFmpeg (>= 6.0, with `ddagrab` and H.264 encoders) bundled with its license notice.
- Per-user Inno Setup Windows installer (`clipaz-<version>-windows-x64-setup.exe`): no UAC prompt, Start Menu shortcut, optional Desktop shortcut, clean uninstaller, and clean in-place upgrades.
- Portable archive (`clipaz-<version>-windows-x64-portable.zip`) with the same bundled files.
- Automated tag-triggered GitHub Release workflow (`v*` tags) publishing the installer, portable `.zip`, and `SHA256SUMS.txt`.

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
                      ├─ verify tag matches Cargo.toml version
                      ├─ fmt + clippy + tests (ubuntu-latest & windows-latest)
                      ├─ cargo build --release (windows-latest, static CRT)
                      ├─ fetch-ffmpeg.ps1 (pinned URL + SHA-256 + ddagrab check)
                      ├─ package.ps1
                      │    ├─ clipaz-0.3.0-windows-x64-portable.zip
                      │    ├─ clipaz-0.3.0-windows-x64-setup.exe (Inno Setup 6)
                      │    └─ SHA256SUMS.txt
                      ├─ smoke test: silent install → verify files → silent uninstall
                      └─ publish GitHub Release with assets
```

**Files**

| File | Change |
|---|---|
| `src/ffmpeg.rs` | New: shared `resolve_ffmpeg_binary` helper (bundled sibling `ffmpeg.exe` before `PATH` on Windows; `ffmpeg` on Linux) |
| `src/capture/windows.rs`, `src/saver.rs`, `src/lib.rs` | Use `resolve_ffmpeg_binary` so capture and saving always run the same FFmpeg |
| `packaging/windows/ffmpeg.json` | New: pinned FFmpeg version, download URL, archive SHA-256, and source URL |
| `packaging/windows/THIRD-PARTY-NOTICES.txt` | New: FFmpeg version, source link, and GPL redistribution notice |
| `packaging/windows/fetch-ffmpeg.ps1` | New: downloads, verifies SHA-256, extracts `ffmpeg.exe` + license, and verifies `ddagrab` filter support |
| `packaging/windows/clipaz.iss` | New: Inno Setup 6 installer script (per-user, LZMA2, Start Menu + optional Desktop shortcut, clean upgrade/uninstall) |
| `packaging/windows/package.ps1` | New: stages the bundle, creates the portable `.zip`, runs `ISCC.exe`, and writes `SHA256SUMS.txt` |
| `.github/workflows/release.yml` | New: builds, smoke-tests, and publishes Windows release assets on `v*` tags (plus `workflow_dispatch` dry run) |
| `README.md`, `Cargo.toml`, `.gemini/thermo-nuclear-review.md` | Document the installer/portable release, bump to `0.3.0`, point review rubric at `SDD-v0.3.md` |

**New Rust dependencies:** none. Inno Setup 6 is pre-installed on GitHub Actions `windows-latest`.

## 3. Rules

The hard invariants in [the review rubric](../.gemini/thermo-nuclear-review.md) and the v0.2 rules still apply. v0.3 adds three:

1. **No unverified binaries:** FFmpeg is always fetched from a pinned versioned URL and verified against a committed SHA-256 checksum before packaging.
2. **Bundled FFmpeg wins:** when `ffmpeg.exe` sits beside `clipaz.exe`, both capture and saving must invoke that exact executable, never an older or broken `ffmpeg` on `PATH`.
3. **Uninstalling never deletes user data:** uninstalling `clipaz` removes installed program files and shortcuts only; saved clips in `<Videos>\clipaz` and saved settings are never touched.

Each slice is one branch and one PR, written test-first where Rust code changes, and leaves a working app.

## 4. Slices

### Slice 12: Deterministic bundled FFmpeg lookup

At the end, both `WindowsCapture` and `FfmpegSaver` reliably prefer a sibling `ffmpeg.exe` next to `clipaz.exe` over any `ffmpeg` on `PATH`, regardless of working directory or user `PATH` configuration.

**Tasks**
- [ ] 12.1 Add `src/ffmpeg.rs` with a pure `resolve_ffmpeg_binary_near(exe_path: Option<&Path>) -> OsString` helper and `resolve_ffmpeg_binary() -> OsString`
- [ ] 12.2 Wire `WindowsCapture::start` and `FfmpegSaver::new` to use `resolve_ffmpeg_binary()`
- [ ] 12.3 Point `.gemini/thermo-nuclear-review.md` at `docs/SDD-v0.3.md`

**Spec**
- `resolve_ffmpeg_binary_near(exe_path: Option<&Path>) -> OsString` is pure (takes the executable path rather than calling `std::env::current_exe` directly) and compiled on every platform so Linux CI tests it too:
  - On Windows (`#[cfg(windows)]`), if `exe_path` has a parent directory containing an existing file named `ffmpeg.exe` (via `is_file()`, not just `exists()` so a directory named `ffmpeg.exe` is ignored), return that full path; otherwise return `"ffmpeg"`.
  - On non-Windows (`#[cfg(not(windows))]`), return `"ffmpeg"` (or accept the candidate filename in an internal testable helper `resolve_sibling_binary(exe_path: Option<&Path>, binary_name: &str, fallback: &str)` so the sibling-file resolution logic is exercised on both Linux and Windows CI).
- `resolve_ffmpeg_binary()` calls `resolve_ffmpeg_binary_near(std::env::current_exe().ok().as_deref())`. It never panics if `current_exe()` fails.
- `WindowsCapture::start` uses `resolve_ffmpeg_binary()` instead of hardcoded `"ffmpeg"`. If `ffmpeg` is missing, the error message still instructs placing `ffmpeg.exe` next to `clipaz.exe` (or reinstalling clipaz).
- `FfmpegSaver::new()` uses `resolve_ffmpeg_binary()` instead of hardcoded `"ffmpeg"`, while `FfmpegSaver::with_binary(...)` continues to honor explicit caller-provided paths untouched.

**Tests**
- `sibling_binary_is_preferred_when_file_exists_next_to_exe`
- `sibling_directory_with_binary_name_falls_back_to_path_name`
- `missing_sibling_binary_falls_back_to_path_name`
- `missing_exe_path_falls_back_to_path_name`
- `ffmpeg_saver_with_binary_preserves_explicit_path`

---

### Slice 13: Windows packaging (FFmpeg bundle, portable `.zip`, and Inno Setup installer)

At the end, running the packaging scripts on Windows produces a verified portable `.zip` and a working per-user Inno Setup installer, verified by an automated install/uninstall smoke test in CI.

**Tasks**
- [ ] 13.1 Add `packaging/windows/ffmpeg.json` (pinned FFmpeg release >= 7.1, URL, SHA-256, source URL) and `packaging/windows/THIRD-PARTY-NOTICES.txt`
- [ ] 13.2 Add `packaging/windows/fetch-ffmpeg.ps1` with SHA-256 verification, extraction of `ffmpeg.exe` + FFmpeg's `LICENSE`, and a `ddagrab` filter check
- [ ] 13.3 Add `packaging/windows/clipaz.iss` (Inno Setup 6 script) and `packaging/windows/package.ps1` (portable `.zip` + setup `.exe` + `SHA256SUMS.txt`)
- [ ] 13.4 Add a CI packaging smoke test on `windows-latest` (silent install, file verification, silent uninstall, cleanup verification)

**Spec**

`packaging/windows/ffmpeg.json`
- Stores pinned `version`, `url`, `sha256`, `source_url`, and `license`.
- Uses a stable, versioned Windows `x64` static build (e.g. `gyan.dev` `essentials` release build or tagged BtbN build) — never a floating `latest` URL.

`packaging/windows/fetch-ffmpeg.ps1`
- Reads `ffmpeg.json` and downloads the archive into a staging/cache directory (reusing a cached archive only if its SHA-256 matches).
- Fails with a non-zero exit code if the computed SHA-256 differs from `ffmpeg.json`.
- Extracts `ffmpeg.exe` and the upstream `LICENSE` file (renamed `LICENSE-FFMPEG.txt`) to the output staging directory.
- Runs `ffmpeg.exe -hide_banner -filters` and fails if `ddagrab` is not present.

`packaging/windows/clipaz.iss`
- Stable `AppId` GUID (never changed across releases so upgrades replace in place cleanly).
- `AppVersion` passed in via `/DAppVersion=<version>` from `package.ps1` (single source of truth: `Cargo.toml`).
- `PrivilegesRequired=lowest` (per-user install into `{autopf}\clipaz`, i.e. `%LOCALAPPDATA%\Programs\clipaz`, with no UAC admin prompt).
- `ArchitecturesAllowed=x64compatible` and `ArchitecturesInstallIn64BitMode=x64compatible`.
- `CloseApplications=yes` so upgrading or uninstalling while `clipaz` is open prompts/closes cleanly.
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

**CI Smoke Test (`windows-latest`)**
- Runs `fetch-ffmpeg.ps1` and `package.ps1`.
- Verifies `SHA256SUMS.txt` matches both files.
- Extracts the portable `.zip` and confirms all 4 expected files exist inside the versioned root folder.
- Runs `clipaz-<version>-windows-x64-setup.exe /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /DIR=<temp>\clipaz-install`.
- Verifies `clipaz.exe`, `ffmpeg.exe`, `THIRD-PARTY-NOTICES.txt`, `LICENSE-FFMPEG.txt`, and `unins000.exe` exist in the install directory.
- Runs `unins000.exe /VERYSILENT /SUPPRESSMSGBOXES /NORESTART` and verifies the installed binaries are removed.

**Check on a Windows PC**
- [ ] Double-clicking `clipaz-<version>-windows-x64-setup.exe` installs without a UAC admin prompt
- [ ] Launching from the Start Menu records immediately and saves a playable `.mp4` on `Ctrl+F10` even on a PC with no FFmpeg installed (and on a PC with an older FFmpeg on `PATH`)
- [ ] Running the installer a second time upgrades cleanly in place without duplicate Add/Remove Programs entries
- [ ] Uninstalling via Windows Installed Apps removes the app and shortcuts while leaving saved clips in `<Videos>\clipaz` intact
- [ ] Extracting the portable `.zip` and double-clicking `clipaz.exe` works with no install

---

### Slice 14: Automated GitHub Releases and v0.3.0

At the end, pushing a `v0.3.0` tag builds, verifies, and publishes the Windows installer and portable `.zip` directly to GitHub Releases.

**Tasks**
- [ ] 14.1 Add `.github/workflows/release.yml` triggered on `v*` tags and `workflow_dispatch` (dry-run mode that uploads workflow artifacts without publishing a release)
- [ ] 14.2 Enforce tag-to-`Cargo.toml` version matching and minimal workflow permissions (`contents: read` on build/test jobs, `contents: write` only on the publish job)
- [ ] 14.3 Update `README.md` for the Windows installer and portable `.zip` (removing "FFmpeg is a separate download" from known limits) and bump `Cargo.toml` to `0.3.0`

**Spec**
- `release.yml` has three jobs:
  1. `verify`: checks out code, verifies `github.ref_name == "v<Cargo.toml version>"` on tag triggers, runs `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test` on both `ubuntu-latest` and `windows-latest`.
  2. `package-windows` (needs `verify`, runs on `windows-latest`): builds `cargo build --release`, runs `fetch-ffmpeg.ps1`, runs `package.ps1`, runs the silent install/uninstall smoke test, and uploads `dist/*` as a workflow artifact.
  3. `publish` (needs `package-windows`, runs only on `startsWith(github.ref, 'refs/tags/v')`, `permissions: { contents: write }`): downloads the artifact and creates a GitHub Release via `gh release create` with `--generate-notes`, attaching `clipaz-<version>-windows-x64-setup.exe`, `clipaz-<version>-windows-x64-portable.zip`, and `SHA256SUMS.txt`.
- Existing `.github/workflows/rust.yml` stays fast on every push/PR (no FFmpeg download on regular PRs unless packaging files change, or handled via the manual `workflow_dispatch` dry run in `release.yml`).
- `README.md` leads the Windows section with downloading the installer from GitHub Releases (no separate FFmpeg setup), followed by the portable `.zip` option and building from source.

**Check**
- [ ] Running `release.yml` via `workflow_dispatch` succeeds and produces downloadable `setup.exe`, `portable.zip`, and `SHA256SUMS.txt` artifacts
- [ ] Pushing tag `v0.3.0` creates the GitHub Release with all three assets attached and valid checksums

## 5. Known limits

Accepted for v0.3 and listed in the README:
- No audio.
- Changing any setting except the hotkey, or Windows interrupting capture, empties the buffer.
- Only monitors attached to the main graphics adapter can be recorded.
- On Linux, the screen picker opens on every launch.
- Windows installer and executable are not code-signed yet (Windows SmartScreen shows a one-time prompt on first run).
