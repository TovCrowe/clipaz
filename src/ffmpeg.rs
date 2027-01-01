use std::ffi::OsString;
use std::path::Path;

/// Resolves a sibling executable named `binary_name` in the same directory as `exe_path`.
///
/// If `exe_path` has a non-empty parent directory containing an existing file (not a directory)
/// named `binary_name`, returns that full path. Otherwise returns `fallback`.
pub fn resolve_sibling_binary(
    exe_path: Option<&Path>,
    binary_name: &str,
    fallback: &str,
) -> OsString {
    if !binary_name.is_empty()
        && let Some(parent) = exe_path.and_then(Path::parent)
        && !parent.as_os_str().is_empty()
    {
        let candidate = parent.join(binary_name);
        if candidate.is_file() {
            return candidate.into_os_string();
        }
    }
    OsString::from(fallback)
}

/// Resolves the `ffmpeg` executable to use for an application running at `exe_path`.
///
/// On Windows, prefers a bundled `ffmpeg.exe` sitting beside `exe_path` over `PATH`, falling
/// back to `"ffmpeg"`. On non-Windows platforms, always returns `"ffmpeg"`.
pub fn resolve_ffmpeg_binary_near(exe_path: Option<&Path>) -> OsString {
    if cfg!(windows) {
        resolve_sibling_binary(exe_path, "ffmpeg.exe", "ffmpeg")
    } else {
        OsString::from("ffmpeg")
    }
}

/// Resolves the `ffmpeg` executable for the currently running `clipaz` process.
///
/// Uses [`std::env::current_exe`] when available and falls back to `"ffmpeg"` without panicking
/// if the current executable path cannot be determined.
pub fn resolve_ffmpeg_binary() -> OsString {
    resolve_ffmpeg_binary_near(std::env::current_exe().ok().as_deref())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{resolve_ffmpeg_binary_near, resolve_sibling_binary};

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "clipaz-ffmpeg-test-{}-{}-{}",
                std::process::id(),
                label,
                id
            ));
            fs::create_dir_all(&path).expect("create isolated test dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn sibling_binary_is_preferred_when_file_exists_next_to_exe() {
        let dir = TestDir::new("sibling-exists");
        let exe = dir.path().join("clipaz.exe");
        let sibling = dir.path().join("ffmpeg.exe");
        fs::write(&sibling, b"stub").expect("create sibling binary file");

        let resolved = resolve_sibling_binary(Some(&exe), "ffmpeg.exe", "ffmpeg");
        assert_eq!(resolved, sibling.into_os_string());
    }

    #[test]
    fn sibling_directory_with_binary_name_falls_back_to_path_name() {
        let dir = TestDir::new("sibling-is-dir");
        let exe = dir.path().join("clipaz.exe");
        let sibling_dir = dir.path().join("ffmpeg.exe");
        fs::create_dir(&sibling_dir).expect("create directory named like binary");

        let resolved = resolve_sibling_binary(Some(&exe), "ffmpeg.exe", "ffmpeg");
        assert_eq!(resolved, OsString::from("ffmpeg"));
    }

    #[test]
    fn missing_sibling_binary_falls_back_to_path_name() {
        let dir = TestDir::new("sibling-missing");
        let exe = dir.path().join("clipaz.exe");

        let resolved = resolve_sibling_binary(Some(&exe), "ffmpeg.exe", "ffmpeg");
        assert_eq!(resolved, OsString::from("ffmpeg"));

        // Empty binary_name must also fall back rather than resolving the parent directory.
        let empty_name = resolve_sibling_binary(Some(&exe), "", "ffmpeg");
        assert_eq!(empty_name, OsString::from("ffmpeg"));
    }

    #[test]
    fn missing_exe_path_falls_back_to_path_name() {
        assert_eq!(
            resolve_sibling_binary(None, "ffmpeg.exe", "ffmpeg"),
            OsString::from("ffmpeg")
        );
        assert_eq!(
            resolve_sibling_binary(Some(Path::new("")), "ffmpeg.exe", "ffmpeg"),
            OsString::from("ffmpeg")
        );
        assert_eq!(
            resolve_sibling_binary(Some(Path::new("clipaz.exe")), "ffmpeg.exe", "ffmpeg"),
            OsString::from("ffmpeg")
        );
    }

    #[test]
    fn resolve_ffmpeg_binary_near_matches_platform_behavior() {
        let dir = TestDir::new("platform-behavior");
        let exe = dir.path().join("clipaz.exe");
        let sibling = dir.path().join("ffmpeg.exe");
        fs::write(&sibling, b"stub").expect("create sibling ffmpeg.exe");

        let resolved = resolve_ffmpeg_binary_near(Some(&exe));
        if cfg!(windows) {
            assert_eq!(resolved, sibling.into_os_string());
        } else {
            assert_eq!(resolved, OsString::from("ffmpeg"));
        }

        let missing_dir = TestDir::new("platform-behavior-missing");
        let missing_exe = missing_dir.path().join("clipaz.exe");
        assert_eq!(
            resolve_ffmpeg_binary_near(Some(&missing_exe)),
            OsString::from("ffmpeg")
        );
    }
}
