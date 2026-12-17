pub mod fake;

use crate::error::ClipazError;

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
}
