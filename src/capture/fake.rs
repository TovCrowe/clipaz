use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::capture::{CaptureBackend, StopHandle};
use crate::error::ClipazError;

/// A scripted event yielded by [`FakeCaptureBackend::read_chunk`].
#[derive(Debug)]
pub enum FakeCaptureEvent {
    /// Yields raw bytes (split across reads if larger than the caller's buffer).
    Chunk(Vec<u8>),
    /// Signals clean end-of-stream (`Ok(0)`).
    Eof,
    /// Returns an injected error.
    Error(ClipazError),
}

/// Deterministic in-memory [`CaptureBackend`] for tests.
#[derive(Debug)]
pub struct FakeCaptureBackend {
    events: VecDeque<FakeCaptureEvent>,
    pending: Option<(Vec<u8>, usize)>,
    stopped: Arc<AtomicBool>,
}

impl FakeCaptureBackend {
    /// Creates a fake capture backend from scripted events and a shared stop flag.
    pub fn new(
        events: impl IntoIterator<Item = FakeCaptureEvent>,
        stopped: Arc<AtomicBool>,
    ) -> Self {
        Self {
            events: events.into_iter().collect(),
            pending: None,
            stopped,
        }
    }
}

impl CaptureBackend for FakeCaptureBackend {
    fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, ClipazError> {
        if self.stopped.load(Ordering::Acquire) || buf.is_empty() {
            return Ok(0);
        }

        if let Some((data, offset)) = &mut self.pending {
            let remaining = &data[*offset..];
            let len = remaining.len().min(buf.len());
            buf[..len].copy_from_slice(&remaining[..len]);
            *offset += len;
            if *offset == data.len() {
                self.pending = None;
            }
            return Ok(len);
        }

        while let Some(event) = self.events.pop_front() {
            match event {
                FakeCaptureEvent::Chunk(data) => {
                    if data.is_empty() {
                        continue;
                    }
                    let len = data.len().min(buf.len());
                    buf[..len].copy_from_slice(&data[..len]);
                    if len < data.len() {
                        self.pending = Some((data, len));
                    }
                    return Ok(len);
                }
                FakeCaptureEvent::Eof => {
                    self.events.clear();
                    return Ok(0);
                }
                FakeCaptureEvent::Error(err) => return Err(err),
            }
        }

        Ok(0)
    }

    fn stop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        self.pending = None;
        self.events.clear();
    }

    fn stop_handle(&self) -> Option<StopHandle> {
        let stopped = Arc::clone(&self.stopped);
        Some(Arc::new(move || {
            stopped.store(true, Ordering::Release);
        }))
    }
}

impl Drop for FakeCaptureBackend {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::atomic::Ordering;

    use super::*;

    #[test]
    fn fake_capture_yields_scripted_chunks_then_eof() {
        let stopped = Arc::new(AtomicBool::new(false));
        let mut backend = FakeCaptureBackend::new(
            [
                FakeCaptureEvent::Chunk(b"hello".to_vec()),
                FakeCaptureEvent::Chunk(b"world".to_vec()),
            ],
            Arc::clone(&stopped),
        );

        let mut buf = [0u8; 16];

        let n1 = backend.read_chunk(&mut buf).unwrap();
        assert_eq!(&buf[..n1], b"hello");

        let n2 = backend.read_chunk(&mut buf).unwrap();
        assert_eq!(&buf[..n2], b"world");

        let n3 = backend.read_chunk(&mut buf).unwrap();
        assert_eq!(n3, 0);

        // Subsequent reads after EOF continue returning Ok(0).
        let n4 = backend.read_chunk(&mut buf).unwrap();
        assert_eq!(n4, 0);
    }

    #[test]
    fn fake_capture_propagates_injected_error() {
        let stopped = Arc::new(AtomicBool::new(false));
        let mut backend = FakeCaptureBackend::new(
            [
                FakeCaptureEvent::Chunk(b"ok".to_vec()),
                FakeCaptureEvent::Error(ClipazError::Io(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "encoder pipe broken",
                ))),
            ],
            Arc::clone(&stopped),
        );

        let mut buf = [0u8; 16];
        let n = backend.read_chunk(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"ok");

        let err = backend.read_chunk(&mut buf).unwrap_err();
        assert!(
            matches!(err, ClipazError::Io(ref e) if e.kind() == io::ErrorKind::BrokenPipe),
            "expected BrokenPipe Io error, got {err:?}"
        );
    }

    #[test]
    fn fake_capture_marks_stopped_on_drop() {
        let stopped = Arc::new(AtomicBool::new(false));
        {
            let _backend = FakeCaptureBackend::new([], Arc::clone(&stopped));
            assert!(!stopped.load(Ordering::SeqCst));
        }
        assert!(stopped.load(Ordering::SeqCst));
    }

    #[test]
    fn fake_capture_splits_chunk_larger_than_buffer() {
        let stopped = Arc::new(AtomicBool::new(false));
        let mut backend = FakeCaptureBackend::new(
            [FakeCaptureEvent::Chunk(b"abcdef".to_vec())],
            Arc::clone(&stopped),
        );

        let mut buf = [0u8; 4];

        let n1 = backend.read_chunk(&mut buf).unwrap();
        assert_eq!(&buf[..n1], b"abcd");

        let n2 = backend.read_chunk(&mut buf).unwrap();
        assert_eq!(&buf[..n2], b"ef");

        let n3 = backend.read_chunk(&mut buf).unwrap();
        assert_eq!(n3, 0);
    }

    #[test]
    fn fake_capture_handles_empty_output_buffer_without_consuming_chunk() {
        let stopped = Arc::new(AtomicBool::new(false));
        let mut backend = FakeCaptureBackend::new(
            [FakeCaptureEvent::Chunk(b"abc".to_vec())],
            Arc::clone(&stopped),
        );

        let mut empty = [];
        assert_eq!(backend.read_chunk(&mut empty).unwrap(), 0);

        let mut buf = [0u8; 8];
        let n = backend.read_chunk(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"abc");
    }

    #[test]
    fn fake_capture_returns_eof_after_stop() {
        let stopped = Arc::new(AtomicBool::new(false));
        let mut backend = FakeCaptureBackend::new(
            [
                FakeCaptureEvent::Chunk(b"first".to_vec()),
                FakeCaptureEvent::Chunk(b"never-read".to_vec()),
            ],
            Arc::clone(&stopped),
        );

        let mut buf = [0u8; 16];
        let n1 = backend.read_chunk(&mut buf).unwrap();
        assert_eq!(&buf[..n1], b"first");

        backend.stop();
        assert!(stopped.load(Ordering::SeqCst));
        assert_eq!(backend.read_chunk(&mut buf).unwrap(), 0);
    }

    #[test]
    fn fake_capture_returns_eof_on_explicit_eof_event() {
        let stopped = Arc::new(AtomicBool::new(false));
        let mut backend = FakeCaptureBackend::new(
            [
                FakeCaptureEvent::Chunk(b"before".to_vec()),
                FakeCaptureEvent::Eof,
                FakeCaptureEvent::Chunk(b"after".to_vec()),
            ],
            Arc::clone(&stopped),
        );

        let mut buf = [0u8; 16];
        let n1 = backend.read_chunk(&mut buf).unwrap();
        assert_eq!(&buf[..n1], b"before");
        assert_eq!(backend.read_chunk(&mut buf).unwrap(), 0);
        // EOF stays sticky; events scripted after Eof are never yielded.
        assert_eq!(backend.read_chunk(&mut buf).unwrap(), 0);
    }

    #[test]
    fn fake_capture_skips_empty_scripted_chunks() {
        let stopped = Arc::new(AtomicBool::new(false));
        let mut backend = FakeCaptureBackend::new(
            [
                FakeCaptureEvent::Chunk(Vec::new()),
                FakeCaptureEvent::Chunk(b"data".to_vec()),
            ],
            Arc::clone(&stopped),
        );

        let mut buf = [0u8; 16];
        let n1 = backend.read_chunk(&mut buf).unwrap();
        assert_eq!(&buf[..n1], b"data");
        assert_eq!(backend.read_chunk(&mut buf).unwrap(), 0);
    }

    #[test]
    fn capture_backend_is_send_and_object_safe() {
        fn assert_send<T: Send>() {}
        assert_send::<FakeCaptureBackend>();
        assert_send::<Box<dyn CaptureBackend>>();

        let stopped = Arc::new(AtomicBool::new(false));
        let mut boxed: Box<dyn CaptureBackend> = Box::new(FakeCaptureBackend::new(
            [FakeCaptureEvent::Chunk(b"dyn".to_vec())],
            Arc::clone(&stopped),
        ));

        let mut buf = [0u8; 8];
        let n = boxed.read_chunk(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"dyn");
        drop(boxed);
        assert!(stopped.load(Ordering::SeqCst));
    }

    #[test]
    fn fake_capture_stop_handle_marks_stopped_and_returns_eof() {
        let stopped = Arc::new(AtomicBool::new(false));
        let mut backend = FakeCaptureBackend::new(
            [FakeCaptureEvent::Chunk(b"never-read".to_vec())],
            Arc::clone(&stopped),
        );

        let handle = backend
            .stop_handle()
            .expect("FakeCaptureBackend should provide a stop_handle");
        handle();

        assert!(stopped.load(Ordering::Acquire));
        let mut buf = [0u8; 16];
        assert_eq!(backend.read_chunk(&mut buf).unwrap(), 0);
    }
}
