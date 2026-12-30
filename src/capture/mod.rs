pub mod fake;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "linux")]
pub mod linux_portal;
pub mod test_pattern;
pub mod windows;

use std::io::{self, Read};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdout, Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::error::ClipazError;

/// Thread-safe callback that interrupts an in-flight [`CaptureBackend::read_chunk`]
/// and initiates backend shutdown.
///
/// Implementations MUST be idempotent and safe to invoke even after the backend
/// has already stopped or been dropped (e.g. synchronize child-process signaling
/// with reaping rather than signaling a raw PID).
pub type StopHandle = Arc<dyn Fn() + Send + Sync>;

/// Abstraction over a media capture source yielding encoded stream chunks.
pub trait CaptureBackend: Send {
    /// Reads the next available chunk of encoded bytes into `buf`.
    ///
    /// Returns the number of bytes written to `buf`. Returns `Ok(0)` when the
    /// stream has reached end-of-stream (EOF), or when `buf` is empty (without
    /// advancing or terminating the stream).
    ///
    /// # Errors
    /// Returns [`ClipazError`] if reading from the underlying capture source fails.
    fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, ClipazError>;

    /// Stops capture and releases backend resources.
    ///
    /// Implementations MUST be idempotent because `stop` is also invoked on `Drop`.
    fn stop(&mut self);

    /// Returns an optional thread-safe handle that interrupts a blocked `read_chunk`
    /// call when [`crate::app::App::shutdown`] runs.
    ///
    /// Backends whose `read_chunk` may block indefinitely SHOULD override this so
    /// shutdown can wake and join the reader thread promptly.
    fn stop_handle(&self) -> Option<StopHandle> {
        None
    }
}

/// Result of a single read attempt from a [`ChildStream`].
pub(crate) enum StreamRead {
    /// Read `n` bytes into the caller's buffer (`0` when `buf` was empty).
    Bytes(usize),
    /// The stream was explicitly stopped or had already reached EOF.
    Stopped,
    /// The child closed stdout without `stop` being requested, and has now been reaped.
    Exited(Option<ExitStatus>),
}

/// Shared lifecycle wrapper for child-process capture backends (`gst-launch-1.0`, `ffmpeg`)
/// that stream MPEG-TS bytes over stdout.
///
/// Guarantees child process kill+reap on [`ChildStream::stop`], [`Drop`], and via
/// its thread-safe [`StopHandle`].
pub(crate) struct ChildStream {
    child: Arc<Mutex<Option<Child>>>,
    stdout: Option<ChildStdout>,
    stopped: Arc<AtomicBool>,
}

impl ChildStream {
    /// Spawns a configured [`Command`] (which must set `stdout(Stdio::piped())`) in an
    /// isolated process group on Unix and captures its stdout pipe.
    pub(crate) fn spawn_command(cmd: &mut Command) -> Result<Self, ClipazError> {
        // Place the child in its own process group so terminal Ctrl+C (SIGINT) is
        // delivered only to `clipaz`, letting `App::shutdown()` stop and reap it
        // cleanly without racing against an unexpected non-zero child exit.
        #[cfg(unix)]
        cmd.process_group(0);

        crate::hide_console_window(cmd);

        let mut child = cmd.spawn().map_err(|err| {
            ClipazError::CaptureStart(format!(
                "failed to spawn '{}': {err}",
                cmd.get_program().to_string_lossy()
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

    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub(crate) fn read_outcome(&mut self, buf: &mut [u8]) -> Result<StreamRead, ClipazError> {
        if self.stopped.load(Ordering::Acquire) {
            return Ok(StreamRead::Stopped);
        }
        if buf.is_empty() {
            return Ok(StreamRead::Bytes(0));
        }

        let Some(stdout) = self.stdout.as_mut() else {
            return Ok(StreamRead::Stopped);
        };

        loop {
            match stdout.read(buf) {
                Ok(0) => {
                    self.stdout = None;
                    if self.stopped.load(Ordering::Acquire) {
                        return Ok(StreamRead::Stopped);
                    }
                    let child = {
                        let mut guard = self.child.lock().unwrap_or_else(PoisonError::into_inner);
                        guard.take()
                    };
                    let status = if let Some(child) = child {
                        Some(ChildReapGuard::new(child).wait()?)
                    } else {
                        None
                    };
                    if self.stopped.load(Ordering::Acquire) {
                        return Ok(StreamRead::Stopped);
                    }
                    return Ok(StreamRead::Exited(status));
                }
                Ok(n) => return Ok(StreamRead::Bytes(n)),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {
                    if self.stopped.load(Ordering::Acquire) {
                        return Ok(StreamRead::Stopped);
                    }
                }
                Err(err) => {
                    if self.stopped.load(Ordering::Acquire) {
                        return Ok(StreamRead::Stopped);
                    }
                    return Err(ClipazError::Io(err));
                }
            }
        }
    }

    pub(crate) fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, ClipazError> {
        match self.read_outcome(buf)? {
            StreamRead::Bytes(n) => Ok(n),
            StreamRead::Stopped => Ok(0),
            StreamRead::Exited(Some(status)) if !status.success() => {
                Err(ClipazError::CaptureStopped)
            }
            StreamRead::Exited(_) => Ok(0),
        }
    }

    pub(crate) fn stop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        kill_and_reap(&self.child);
        self.stdout = None;
    }

    pub(crate) fn stop_handle(&self) -> StopHandle {
        let child = Arc::clone(&self.child);
        let stopped = Arc::clone(&self.stopped);
        Arc::new(move || {
            stopped.store(true, Ordering::Release);
            kill_and_reap(&child);
        })
    }
}

impl Drop for ChildStream {
    fn drop(&mut self) {
        self.stop();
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
