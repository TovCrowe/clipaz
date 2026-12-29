pub mod fake;
pub mod test_pattern;

use std::sync::Arc;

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
