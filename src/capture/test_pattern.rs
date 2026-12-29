use std::ffi::OsStr;
use std::fmt;
use std::io::{self, Read};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::capture::{CaptureBackend, StopHandle};
use crate::config::Config;
use crate::error::ClipazError;

const TEST_PATTERN_WIDTH: u32 = 640;
const TEST_PATTERN_HEIGHT: u32 = 360;

/// Builds the `gst-launch-1.0` arguments for a live `videotestsrc` H.264 MPEG-TS pipeline
/// emitting stream bytes to stdout (`fdsink fd=1`).
pub fn build_pipeline_args(config: &Config) -> Vec<String> {
    vec![
        "-q".to_string(),
        "videotestsrc".to_string(),
        "is-live=true".to_string(),
        "!".to_string(),
        format!(
            "video/x-raw,width={TEST_PATTERN_WIDTH},height={TEST_PATTERN_HEIGHT},framerate={}/1",
            config.fps
        ),
        "!".to_string(),
        "x264enc".to_string(),
        "tune=zerolatency".to_string(),
        "speed-preset=ultrafast".to_string(),
        format!("bitrate={}", config.bitrate_kbps),
        format!("key-int-max={}", config.fps),
        "!".to_string(),
        "h264parse".to_string(),
        "config-interval=-1".to_string(),
        "!".to_string(),
        "mpegtsmux".to_string(),
        "!".to_string(),
        "fdsink".to_string(),
        "fd=1".to_string(),
    ]
}

/// Cross-platform software test-pattern [`CaptureBackend`] backed by `gst-launch-1.0`.
///
/// Always kills and reaps the underlying child process in [`Drop`].
pub struct TestPatternCapture {
    child: Arc<Mutex<Option<Child>>>,
    stdout: Option<ChildStdout>,
    stopped: Arc<AtomicBool>,
}

impl fmt::Debug for TestPatternCapture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TestPatternCapture")
            .field("stopped", &self.stopped.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl TestPatternCapture {
    /// Validates `config` and spawns `gst-launch-1.0` with the test-pattern pipeline.
    ///
    /// # Errors
    /// Returns [`ClipazError::InvalidConfig`] if `config` is invalid, or
    /// [`ClipazError::CaptureStart`] if spawning `gst-launch-1.0` fails.
    pub fn start(config: &Config) -> Result<Self, ClipazError> {
        Self::start_with_binary("gst-launch-1.0", config)
    }

    /// Validates `config` and spawns `program` with [`build_pipeline_args`].
    ///
    /// # Errors
    /// Returns [`ClipazError::InvalidConfig`] if `config` is invalid, or
    /// [`ClipazError::CaptureStart`] if spawning `program` fails.
    pub fn start_with_binary(
        program: impl AsRef<OsStr>,
        config: &Config,
    ) -> Result<Self, ClipazError> {
        config.validate()?;
        let args = build_pipeline_args(config);
        Self::spawn(program.as_ref(), &args)
    }

    pub(crate) fn spawn(program: &OsStr, args: &[String]) -> Result<Self, ClipazError> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| {
                ClipazError::CaptureStart(format!(
                    "failed to spawn '{}': {err}",
                    program.to_string_lossy()
                ))
            })?;

        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(ClipazError::CaptureStart(
                "capture process stdout pipe unavailable".to_string(),
            ));
        };

        Ok(Self {
            child: Arc::new(Mutex::new(Some(child))),
            stdout: Some(stdout),
            stopped: Arc::new(AtomicBool::new(false)),
        })
    }
}

struct ChildReapGuard(Option<Child>);

impl ChildReapGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn wait(mut self) -> Result<std::process::ExitStatus, io::Error> {
        let Some(child) = self.0.as_mut() else {
            return Err(io::Error::other("child process already reaped"));
        };
        let status = child.wait()?;
        // Disarm Drop only after the child has been successfully reaped.
        self.0 = None;
        Ok(status)
    }
}

impl Drop for ChildReapGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn kill_and_reap(child_slot: &Mutex<Option<Child>>) {
    let mut guard = child_slot.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(mut child) = guard.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

impl CaptureBackend for TestPatternCapture {
    fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, ClipazError> {
        if self.stopped.load(Ordering::Acquire) || buf.is_empty() {
            return Ok(0);
        }

        let Some(stdout) = self.stdout.as_mut() else {
            return Ok(0);
        };

        loop {
            match stdout.read(buf) {
                Ok(0) => {
                    self.stdout = None;
                    if self.stopped.load(Ordering::Acquire) {
                        return Ok(0);
                    }
                    let child = {
                        let mut guard = self.child.lock().unwrap_or_else(PoisonError::into_inner);
                        guard.take()
                    };
                    if let Some(child) = child {
                        let status = ChildReapGuard::new(child).wait()?;
                        if !status.success() && !self.stopped.load(Ordering::Acquire) {
                            return Err(ClipazError::CaptureStopped);
                        }
                    }
                    return Ok(0);
                }
                Ok(n) => return Ok(n),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {
                    if self.stopped.load(Ordering::Acquire) {
                        return Ok(0);
                    }
                }
                Err(err) => {
                    if self.stopped.load(Ordering::Acquire) {
                        return Ok(0);
                    }
                    return Err(ClipazError::Io(err));
                }
            }
        }
    }

    fn stop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        kill_and_reap(&self.child);
        self.stdout = None;
    }

    fn stop_handle(&self) -> Option<StopHandle> {
        let child = Arc::clone(&self.child);
        let stopped = Arc::clone(&self.stopped);
        Some(Arc::new(move || {
            stopped.store(true, Ordering::Release);
            kill_and_reap(&child);
        }))
    }
}

impl Drop for TestPatternCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use super::*;

    fn sample_config() -> Config {
        Config {
            buffer_duration: Duration::from_secs(20),
            max_buffer_bytes: 64 * 1024 * 1024,
            fps: 30,
            bitrate_kbps: 4_500,
            output_dir: PathBuf::from("clips"),
        }
    }

    #[test]
    fn test_pattern_pipeline_args_match_config() {
        let cfg = sample_config();
        let args = build_pipeline_args(&cfg);

        assert_eq!(
            args,
            vec![
                "-q",
                "videotestsrc",
                "is-live=true",
                "!",
                "video/x-raw,width=640,height=360,framerate=30/1",
                "!",
                "x264enc",
                "tune=zerolatency",
                "speed-preset=ultrafast",
                "bitrate=4500",
                "key-int-max=30",
                "!",
                "h264parse",
                "config-interval=-1",
                "!",
                "mpegtsmux",
                "!",
                "fdsink",
                "fd=1",
            ]
        );

        let high_fps_cfg = Config {
            fps: 60,
            bitrate_kbps: 12_000,
            ..cfg
        };
        let high_fps_args = build_pipeline_args(&high_fps_cfg);
        assert!(
            high_fps_args.contains(&"video/x-raw,width=640,height=360,framerate=60/1".to_string())
        );
        assert!(high_fps_args.contains(&"bitrate=12000".to_string()));
        assert!(high_fps_args.contains(&"key-int-max=60".to_string()));
    }

    #[test]
    fn test_pattern_start_rejects_invalid_config() {
        let invalid = Config {
            fps: 0,
            ..sample_config()
        };

        let err = TestPatternCapture::start(&invalid).unwrap_err();
        assert!(
            matches!(err, ClipazError::InvalidConfig(_)),
            "expected InvalidConfig, got {err:?}"
        );
    }

    #[test]
    fn test_pattern_missing_binary_returns_capture_start_error() {
        let err = TestPatternCapture::start_with_binary(
            "clipaz-nonexistent-gst-launch-binary",
            &sample_config(),
        )
        .unwrap_err();

        assert!(
            matches!(err, ClipazError::CaptureStart(ref msg) if !msg.is_empty()),
            "expected CaptureStart error, got {err:?}"
        );
    }

    #[test]
    fn test_pattern_capture_is_send() {
        fn assert_send<T: CaptureBackend + Send + fmt::Debug>() {}
        assert_send::<TestPatternCapture>();
    }

    #[cfg(unix)]
    #[test]
    fn test_pattern_reads_stdout_chunks_until_clean_eof() {
        let args = vec!["-c".to_string(), "printf 'hello-mpegts'".to_string()];
        let mut backend = TestPatternCapture::spawn(OsStr::new("/bin/sh"), &args).unwrap();

        let mut received = Vec::new();
        let mut buf = [0u8; 5];
        loop {
            let n = backend.read_chunk(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            received.extend_from_slice(&buf[..n]);
        }

        assert_eq!(received, b"hello-mpegts");
        // Subsequent reads after EOF continue returning Ok(0).
        assert_eq!(backend.read_chunk(&mut buf).unwrap(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn test_pattern_handles_empty_read_buffer_without_consuming_stream() {
        let args = vec!["-c".to_string(), "printf 'abc'".to_string()];
        let mut backend = TestPatternCapture::spawn(OsStr::new("/bin/sh"), &args).unwrap();

        let mut empty = [];
        assert_eq!(backend.read_chunk(&mut empty).unwrap(), 0);

        let mut received = Vec::new();
        let mut buf = [0u8; 8];
        loop {
            let n = backend.read_chunk(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            received.extend_from_slice(&buf[..n]);
        }
        assert_eq!(received, b"abc");
    }

    #[cfg(unix)]
    #[test]
    fn test_pattern_reports_capture_stopped_on_non_zero_exit() {
        let args = vec!["-c".to_string(), "exit 7".to_string()];
        let mut backend = TestPatternCapture::spawn(OsStr::new("/bin/sh"), &args).unwrap();

        let mut buf = [0u8; 16];
        let err = backend.read_chunk(&mut buf).unwrap_err();
        assert!(
            matches!(err, ClipazError::CaptureStopped),
            "expected CaptureStopped on non-zero child exit, got {err:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_pattern_drop_kills_and_reaps_running_child() {
        use std::process::Command;

        // Print the child PID followed by newline, then exec sleep so killing the child
        // terminates it directly with no lingering subshell.
        let args = vec![
            "-c".to_string(),
            "printf '%s\\n' \"$$\"; exec sleep 60".to_string(),
        ];
        let mut backend = TestPatternCapture::spawn(OsStr::new("/bin/sh"), &args).unwrap();

        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        while !line.ends_with(b"\n") {
            let n = backend.read_chunk(&mut byte).unwrap();
            assert_eq!(n, 1, "child should emit its PID before sleeping");
            line.push(byte[0]);
        }
        let pid_str = std::str::from_utf8(&line).unwrap().trim().to_string();
        let pid: u32 = pid_str.parse().expect("valid numeric PID");

        // Dropping the backend must synchronously kill and reap the child process.
        drop(backend);

        // `kill -0 <pid>` fails once the process has been killed AND reaped (not a zombie).
        let alive = Command::new("/bin/sh")
            .args(["-c", &format!("kill -0 {pid} 2>/dev/null")])
            .status()
            .expect("invoke kill -0")
            .success();
        assert!(
            !alive,
            "child PID {pid} should be killed and reaped on Drop"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_pattern_stop_handle_unblocks_in_flight_read_chunk() {
        use std::sync::mpsc;
        use std::thread;

        let args = vec!["-c".to_string(), "printf 'R'; exec sleep 60".to_string()];
        let mut backend = TestPatternCapture::spawn(OsStr::new("/bin/sh"), &args).unwrap();
        let stop_handle = backend
            .stop_handle()
            .expect("TestPatternCapture must provide a stop_handle");

        // Wait deterministically for the child to start and emit its readiness byte.
        let mut ready = [0u8; 1];
        assert_eq!(backend.read_chunk(&mut ready).unwrap(), 1);
        assert_eq!(&ready, b"R");

        let (entered_tx, entered_rx) = mpsc::channel();
        let reader = thread::spawn(move || {
            let _ = entered_tx.send(());
            let mut buf = [0u8; 16];
            backend.read_chunk(&mut buf)
        });

        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader thread should enter read_chunk");

        // Invoking stop_handle must kill/reap the child and unblock read_chunk cleanly.
        stop_handle();
        // Second invocation must be an idempotent no-op.
        stop_handle();

        let result = reader.join().expect("reader thread should not panic");
        assert_eq!(
            result.expect("stopped read_chunk should return Ok(0), not an error"),
            0
        );
    }
}
