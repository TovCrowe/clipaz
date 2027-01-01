pub mod app;
pub mod app_mutex;
pub mod buffer;
pub mod capture;
pub mod config;
pub mod engine;
pub mod error;
pub mod ffmpeg;
pub mod gui;
#[cfg(target_os = "windows")]
pub mod hotkey;
#[cfg(target_os = "linux")]
pub mod hotkey_linux;
pub mod saver;
pub mod settings;

/// Prevents spawned child processes from flashing a console window on Windows.
///
/// No-op on non-Windows platforms.
pub(crate) fn hide_console_window(cmd: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}
