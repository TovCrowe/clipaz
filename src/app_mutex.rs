//! Windows named-mutex coordination for Inno Setup upgrades and uninstalls.
//!
//! Inno Setup checks [`APP_MUTEX_NAME`] before installing or uninstalling so a
//! running `clipaz` instance (along with its windowless `ffmpeg.exe` child) is
//! detected cleanly rather than failing mid-upgrade with files-in-use errors.

/// Session-local Windows mutex name held for the lifetime of the `clipaz` process.
///
/// Uses the `Local\` namespace so per-user installs work without administrator
/// privileges (`SeCreateGlobalPrivilege`). Must match `AppMutex=` in
/// `packaging/windows/clipaz.iss`.
pub const APP_MUTEX_NAME: &str = "Local\\clipaz-running";

/// Encodes `value` as a null-terminated UTF-16 buffer suitable for Win32 `*W` APIs.
pub fn encode_utf16_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Acquires the process-lifetime named mutex on Windows so Inno Setup detects
/// running instances during upgrades and uninstalls.
///
/// The returned OS handle is intentionally kept open until process exit so the
/// mutex remains observable for the entire lifetime of `clipaz`. If creating
/// the mutex fails, a warning is logged to stderr and execution continues.
///
/// No-op on non-Windows platforms.
pub fn acquire_app_mutex() {
    #[cfg(windows)]
    {
        let handle = create_named_mutex(APP_MUTEX_NAME);
        if handle.is_null() {
            eprintln!(
                "Warning: failed to create Windows AppMutex '{APP_MUTEX_NAME}'; \
                 installer/uninstaller may not detect running clipaz"
            );
        }
    }
}

#[cfg(windows)]
fn create_named_mutex(name: &str) -> windows_sys::Win32::Foundation::HANDLE {
    use std::ptr;
    use windows_sys::Win32::System::Threading::CreateMutexW;

    let wide = encode_utf16_null(name);
    // SAFETY: `wide` is a valid, null-terminated UTF-16 slice that outlives the
    // `CreateMutexW` call, and `ptr::null()` requests the default security descriptor.
    unsafe { CreateMutexW(ptr::null(), 0, wide.as_ptr()) }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::{APP_MUTEX_NAME, encode_utf16_null};

    #[test]
    fn app_mutex_name_encodes_as_null_terminated_utf16() {
        let encoded = encode_utf16_null(APP_MUTEX_NAME);
        assert_eq!(encoded.last(), Some(&0));
        let decoded = String::from_utf16(&encoded[..encoded.len() - 1])
            .expect("encoded mutex name should be valid UTF-16");
        assert_eq!(decoded, APP_MUTEX_NAME);
        assert_eq!(encode_utf16_null(""), vec![0]);
    }

    #[test]
    fn app_mutex_name_matches_inno_setup_script() {
        let iss_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("packaging/windows/clipaz.iss");
        let content = fs::read_to_string(&iss_path)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", iss_path.display()));

        let values: Vec<&str> = content
            .lines()
            .map(str::trim)
            .filter(|line| !line.starts_with(';'))
            .filter_map(|line| line.strip_prefix("AppMutex="))
            .map(str::trim)
            .collect();

        assert_eq!(
            values,
            vec![APP_MUTEX_NAME],
            "packaging/windows/clipaz.iss must declare exactly one AppMutex matching APP_MUTEX_NAME"
        );
    }

    #[cfg(windows)]
    #[test]
    fn create_named_mutex_creates_observable_mutex() {
        use std::sync::atomic::{AtomicU64, Ordering};
        use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};

        use super::create_named_mutex;

        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!("Local\\clipaz-test-mutex-{}-{id}", std::process::id());

        let first = create_named_mutex(&name);
        assert!(!first.is_null(), "first CreateMutexW call should succeed");

        let second = create_named_mutex(&name);
        // SAFETY: `GetLastError` reads the calling thread's last-error code with no preconditions.
        let last_error = unsafe { GetLastError() };
        assert!(!second.is_null(), "second CreateMutexW call should succeed");
        assert_eq!(
            last_error, ERROR_ALREADY_EXISTS,
            "second CreateMutexW call must observe the mutex created by the first call"
        );

        // SAFETY: Both `first` and `second` are valid non-null handles returned by `CreateMutexW`.
        unsafe {
            assert_ne!(CloseHandle(second), 0);
            assert_ne!(CloseHandle(first), 0);
        }
    }
}
