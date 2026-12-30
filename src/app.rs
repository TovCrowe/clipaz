use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use crate::buffer::{Chunk, ClipBuffer};
use crate::capture::{CaptureBackend, StopHandle};
use crate::config::Config;
use crate::error::ClipazError;
use crate::saver::{ClipMetadata, ClipSaver};

/// Maximum size of the reusable scratch buffer used by the capture reader thread.
const READ_BUF_SIZE: usize = 64 * 1024;

/// Snapshot of the current clip buffer usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BufferStats {
    /// Total number of encoded bytes currently buffered.
    pub total_bytes: usize,
    /// Number of chunks currently stored in the buffer.
    pub chunk_count: usize,
}

/// Runtime coordinator owning the background capture reader thread, shared clip
/// ring buffer, and clip saver.
pub struct App<S> {
    config: Config,
    buffer: Arc<Mutex<ClipBuffer>>,
    saver: S,
    capturing: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    last_error: Arc<OnceLock<ClipazError>>,
    stop_handle: Option<StopHandle>,
    reader_handle: Option<JoinHandle<()>>,
}

impl<S> fmt::Debug for App<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("App")
            .field("config", &self.config)
            .field("capturing", &self.is_capturing())
            .field("shutdown", &self.shutdown.load(Ordering::Acquire))
            .field("has_error", &self.last_error.get().is_some())
            .finish_non_exhaustive()
    }
}

impl<S: ClipSaver> App<S> {
    /// Validates `config` and starts the background capture reader thread.
    ///
    /// # Errors
    /// Returns [`ClipazError::InvalidConfig`] if `config` fails validation, or
    /// [`ClipazError::Io`] if spawning the reader thread fails.
    pub fn start(
        config: Config,
        backend: impl CaptureBackend + 'static,
        saver: S,
    ) -> Result<Self, ClipazError> {
        config.validate()?;

        let buffer = Arc::new(Mutex::new(ClipBuffer::new(
            config.buffer_duration,
            config.max_buffer_bytes,
        )));
        let read_buf_size = READ_BUF_SIZE.min(config.max_buffer_bytes);
        let capturing = Arc::new(AtomicBool::new(true));
        let shutdown = Arc::new(AtomicBool::new(false));
        let last_error = Arc::new(OnceLock::new());
        let stop_handle = backend.stop_handle();

        let reader_buffer = Arc::clone(&buffer);
        let reader_capturing = Arc::clone(&capturing);
        let reader_shutdown = Arc::clone(&shutdown);
        let reader_error = Arc::clone(&last_error);

        let reader_handle = thread::Builder::new()
            .name("clipaz-reader".to_string())
            .spawn(move || {
                run_reader_loop(
                    backend,
                    read_buf_size,
                    &reader_buffer,
                    &reader_capturing,
                    &reader_shutdown,
                    &reader_error,
                );
            })?;

        Ok(Self {
            config,
            buffer,
            saver,
            capturing,
            shutdown,
            last_error,
            stop_handle,
            reader_handle: Some(reader_handle),
        })
    }

    /// Takes a non-blocking snapshot of the ring buffer and saves it via the configured [`ClipSaver`].
    ///
    /// The buffer mutex is always released before invoking [`ClipSaver::save`].
    ///
    /// # Errors
    /// Returns [`ClipazError::EmptyBuffer`] if no bytes are buffered (without
    /// stopping capture), or any error returned by the configured [`ClipSaver`].
    pub fn save_clip(&self) -> Result<ClipMetadata, ClipazError> {
        let bytes = {
            let guard = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
            guard.snapshot()
        };

        if bytes.is_empty() {
            return Err(ClipazError::EmptyBuffer);
        }

        self.saver.save(&bytes, &self.config.output_dir)
    }
}

impl<S> App<S> {
    /// Returns a point-in-time summary of buffered bytes and chunk count.
    pub fn stats(&self) -> BufferStats {
        let guard = self.buffer.lock().unwrap_or_else(PoisonError::into_inner);
        BufferStats {
            total_bytes: guard.total_bytes(),
            chunk_count: guard.chunk_count(),
        }
    }

    /// Returns `true` while the background capture reader thread is still running.
    ///
    /// Becomes `false` once the reader thread ends for any reason (EOF, error,
    /// explicit shutdown, or unexpected panic). Because the reader thread pushes
    /// any final chunk and records any error before clearing the capturing flag
    /// with `Release` ordering, observing `false` here guarantees subsequent
    /// reads of [`Self::stats`] and [`Self::last_error`] see final values.
    pub fn is_capturing(&self) -> bool {
        self.capturing.load(Ordering::Acquire)
    }

    /// Returns the terminal capture error recorded by the reader thread, if any.
    pub fn last_error(&self) -> Option<&ClipazError> {
        self.last_error.get()
    }

    /// Signals the reader thread to stop, interrupts the backend via its optional
    /// [`StopHandle`], and joins the reader thread (which invokes [`CaptureBackend::stop`]).
    ///
    /// Safe to call multiple times; also invoked automatically on [`Drop`].
    pub fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.capturing.store(false, Ordering::Release);
        if let Some(stop) = self.stop_handle.take() {
            stop();
        }
        if let Some(handle) = self.reader_handle.take() {
            let _ = handle.join();
        }
    }
}

impl<S> Drop for App<S> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct CapturingGuard<'a>(&'a AtomicBool);

impl Drop for CapturingGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn run_reader_loop<B: CaptureBackend>(
    mut backend: B,
    read_buf_size: usize,
    buffer: &Mutex<ClipBuffer>,
    capturing: &AtomicBool,
    shutdown: &AtomicBool,
    last_error: &OnceLock<ClipazError>,
) {
    let _capturing_guard = CapturingGuard(capturing);
    let mut read_buf = vec![0u8; read_buf_size];

    while !shutdown.load(Ordering::Acquire) {
        match backend.read_chunk(&mut read_buf) {
            Ok(0) => break,
            Ok(n) => {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                let Some(slice) = read_buf.get(..n) else {
                    let _ = last_error.set(ClipazError::Io(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "capture backend reported {n} bytes read into a {}-byte buffer",
                            read_buf.len()
                        ),
                    )));
                    break;
                };
                let chunk = Chunk {
                    data: slice.to_vec(),
                    captured_at: Instant::now(),
                };
                let mut guard = buffer.lock().unwrap_or_else(PoisonError::into_inner);
                guard.push(chunk);
            }
            Err(err) => {
                if !shutdown.load(Ordering::Acquire) {
                    let _ = last_error.set(err);
                }
                break;
            }
        }
    }

    // Clear before `backend.stop()` so callers synchronized with backend shutdown
    // immediately observe `is_capturing() == false` and any recorded `last_error`.
    capturing.store(false, Ordering::Release);
    backend.stop();
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex, mpsc};
    use std::thread;
    use std::time::Duration;

    use super::*;
    use crate::capture::fake::{FakeCaptureBackend, FakeCaptureEvent};
    use crate::saver::FfmpegSaver;

    enum BackendCmd {
        Chunk(Vec<u8>),
        Eof,
        Error(ClipazError),
    }

    enum InterruptOutcome {
        Eof,
        Chunk(Vec<u8>),
        Error(ClipazError),
    }

    struct ChannelState {
        queue: VecDeque<BackendCmd>,
        interrupted: bool,
        on_interrupt: Option<InterruptOutcome>,
    }

    /// Condvar-controlled [`CaptureBackend`] that notifies on each `read_chunk` entry
    /// and exposes a [`StopHandle`] so `App::shutdown` can unblock it immediately.
    struct ChannelBackend {
        state: Arc<(Mutex<ChannelState>, Condvar)>,
        read_entered: mpsc::Sender<usize>,
        stop_tx: Option<mpsc::Sender<()>>,
        stopped: Arc<AtomicBool>,
        interrupted: Arc<AtomicBool>,
        timed_out: Arc<AtomicBool>,
        read_calls: Arc<AtomicUsize>,
    }

    struct ChannelBackendHandle {
        state: Arc<(Mutex<ChannelState>, Condvar)>,
        read_entered_rx: mpsc::Receiver<usize>,
        stop_rx: mpsc::Receiver<()>,
        stopped: Arc<AtomicBool>,
        interrupted: Arc<AtomicBool>,
        timed_out: Arc<AtomicBool>,
        read_calls: Arc<AtomicUsize>,
    }

    impl ChannelBackendHandle {
        fn send(&self, cmd: BackendCmd) {
            let (lock, cvar) = &*self.state;
            let mut state = lock.lock().unwrap();
            state.queue.push_back(cmd);
            cvar.notify_all();
        }
    }

    impl ChannelBackend {
        fn pair() -> (Self, ChannelBackendHandle) {
            Self::pair_with_interrupt(InterruptOutcome::Eof)
        }

        fn pair_with_interrupt(on_interrupt: InterruptOutcome) -> (Self, ChannelBackendHandle) {
            let state = Arc::new((
                Mutex::new(ChannelState {
                    queue: VecDeque::new(),
                    interrupted: false,
                    on_interrupt: Some(on_interrupt),
                }),
                Condvar::new(),
            ));
            let (read_entered, read_entered_rx) = mpsc::channel();
            let (stop_tx, stop_rx) = mpsc::channel();
            let stopped = Arc::new(AtomicBool::new(false));
            let interrupted = Arc::new(AtomicBool::new(false));
            let timed_out = Arc::new(AtomicBool::new(false));
            let read_calls = Arc::new(AtomicUsize::new(0));

            let backend = Self {
                state: Arc::clone(&state),
                read_entered,
                stop_tx: Some(stop_tx),
                stopped: Arc::clone(&stopped),
                interrupted: Arc::clone(&interrupted),
                timed_out: Arc::clone(&timed_out),
                read_calls: Arc::clone(&read_calls),
            };
            let handle = ChannelBackendHandle {
                state,
                read_entered_rx,
                stop_rx,
                stopped,
                interrupted,
                timed_out,
                read_calls,
            };
            (backend, handle)
        }
    }

    impl CaptureBackend for ChannelBackend {
        fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, ClipazError> {
            let call_num = self.read_calls.fetch_add(1, Ordering::AcqRel) + 1;
            let _ = self.read_entered.send(call_num);

            let (lock, cvar) = &*self.state;
            let mut state = lock.lock().unwrap();
            while state.queue.is_empty() && !state.interrupted {
                let (guard, wait_res) = cvar.wait_timeout(state, Duration::from_secs(1)).unwrap();
                state = guard;
                if wait_res.timed_out() {
                    self.timed_out.store(true, Ordering::Release);
                    return Ok(0);
                }
            }

            if let Some(cmd) = state.queue.pop_front() {
                return match cmd {
                    BackendCmd::Chunk(data) => {
                        let len = data.len().min(buf.len());
                        buf[..len].copy_from_slice(&data[..len]);
                        Ok(len)
                    }
                    BackendCmd::Eof => Ok(0),
                    BackendCmd::Error(err) => Err(err),
                };
            }

            match state.on_interrupt.take().unwrap_or(InterruptOutcome::Eof) {
                InterruptOutcome::Eof => Ok(0),
                InterruptOutcome::Chunk(data) => {
                    let len = data.len().min(buf.len());
                    buf[..len].copy_from_slice(&data[..len]);
                    Ok(len)
                }
                InterruptOutcome::Error(err) => Err(err),
            }
        }

        fn stop(&mut self) {
            self.stopped.store(true, Ordering::Release);
            if let Some(tx) = self.stop_tx.take() {
                let _ = tx.send(());
            }
        }

        fn stop_handle(&self) -> Option<StopHandle> {
            let state = Arc::clone(&self.state);
            let interrupted = Arc::clone(&self.interrupted);
            Some(Arc::new(move || {
                interrupted.store(true, Ordering::Release);
                let (lock, cvar) = &*state;
                let mut guard = lock.lock().unwrap();
                guard.interrupted = true;
                cvar.notify_all();
            }))
        }
    }

    impl Drop for ChannelBackend {
        fn drop(&mut self) {
            self.stop();
        }
    }

    /// Wraps [`FakeCaptureBackend`] and signals a channel when `stop()` runs so tests
    /// can wait deterministically for EOF/error termination without `thread::sleep`.
    struct NotifyingFakeBackend {
        inner: FakeCaptureBackend,
        stop_tx: Option<mpsc::Sender<()>>,
    }

    impl NotifyingFakeBackend {
        fn new(
            events: impl IntoIterator<Item = FakeCaptureEvent>,
            stopped: Arc<AtomicBool>,
        ) -> (Self, mpsc::Receiver<()>) {
            let (stop_tx, stop_rx) = mpsc::channel();
            (
                Self {
                    inner: FakeCaptureBackend::new(events, stopped),
                    stop_tx: Some(stop_tx),
                },
                stop_rx,
            )
        }
    }

    impl CaptureBackend for NotifyingFakeBackend {
        fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, ClipazError> {
            self.inner.read_chunk(buf)
        }

        fn stop(&mut self) {
            self.inner.stop();
            if let Some(tx) = self.stop_tx.take() {
                let _ = tx.send(());
            }
        }
    }

    impl Drop for NotifyingFakeBackend {
        fn drop(&mut self) {
            self.stop();
        }
    }

    /// Infinite streaming backend that signals once started and only stops when `App`
    /// exits the reader loop and calls `stop()`.
    struct ContinuousBackend {
        started_tx: Option<mpsc::Sender<()>>,
        stopped: Arc<AtomicBool>,
        reads: Arc<AtomicUsize>,
    }

    impl ContinuousBackend {
        fn new() -> (Self, mpsc::Receiver<()>, Arc<AtomicBool>, Arc<AtomicUsize>) {
            let (started_tx, started_rx) = mpsc::channel();
            let stopped = Arc::new(AtomicBool::new(false));
            let reads = Arc::new(AtomicUsize::new(0));
            (
                Self {
                    started_tx: Some(started_tx),
                    stopped: Arc::clone(&stopped),
                    reads: Arc::clone(&reads),
                },
                started_rx,
                stopped,
                reads,
            )
        }
    }

    impl CaptureBackend for ContinuousBackend {
        fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, ClipazError> {
            self.reads.fetch_add(1, Ordering::AcqRel);
            if let Some(tx) = self.started_tx.take() {
                let _ = tx.send(());
            }
            thread::yield_now();
            let len = buf.len().min(64);
            if len == 0 {
                return Ok(0);
            }
            buf[..len].fill(0x47);
            Ok(len)
        }

        fn stop(&mut self) {
            self.stopped.store(true, Ordering::Release);
        }
    }

    impl Drop for ContinuousBackend {
        fn drop(&mut self) {
            self.stop();
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct RecordedSave {
        bytes: Vec<u8>,
        output_dir: PathBuf,
    }

    struct RecordingSaver {
        calls: Mutex<Vec<RecordedSave>>,
        next_results: Mutex<VecDeque<Result<ClipMetadata, ClipazError>>>,
    }

    impl RecordingSaver {
        fn ok_default() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                next_results: Mutex::new(VecDeque::new()),
            }
        }

        fn with_results(
            results: impl IntoIterator<Item = Result<ClipMetadata, ClipazError>>,
        ) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                next_results: Mutex::new(results.into_iter().collect()),
            }
        }

        fn calls(&self) -> Vec<RecordedSave> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl ClipSaver for RecordingSaver {
        fn save(
            &self,
            mpegts_bytes: &[u8],
            output_dir: &Path,
        ) -> Result<ClipMetadata, ClipazError> {
            self.calls.lock().unwrap().push(RecordedSave {
                bytes: mpegts_bytes.to_vec(),
                output_dir: output_dir.to_path_buf(),
            });

            if let Some(res) = self.next_results.lock().unwrap().pop_front() {
                return res;
            }

            Ok(ClipMetadata {
                path: output_dir.join("clip_fake.mp4"),
                bytes_written: mpegts_bytes.len() as u64,
            })
        }
    }

    /// Fake saver that signals upon entry and blocks until released, proving `save_clip()`
    /// does not hold the buffer mutex across `ClipSaver::save`.
    struct BlockingSaver {
        entered_tx: Mutex<Option<mpsc::Sender<()>>>,
        release_rx: Mutex<mpsc::Receiver<()>>,
        saved_bytes: Mutex<Vec<u8>>,
        metadata: ClipMetadata,
    }

    impl BlockingSaver {
        fn new(metadata: ClipMetadata) -> (Self, mpsc::Receiver<()>, mpsc::Sender<()>) {
            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            (
                Self {
                    entered_tx: Mutex::new(Some(entered_tx)),
                    release_rx: Mutex::new(release_rx),
                    saved_bytes: Mutex::new(Vec::new()),
                    metadata,
                },
                entered_rx,
                release_tx,
            )
        }

        fn saved_bytes(&self) -> Vec<u8> {
            self.saved_bytes.lock().unwrap().clone()
        }
    }

    impl ClipSaver for BlockingSaver {
        fn save(
            &self,
            mpegts_bytes: &[u8],
            _output_dir: &Path,
        ) -> Result<ClipMetadata, ClipazError> {
            *self.saved_bytes.lock().unwrap() = mpegts_bytes.to_vec();
            if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            // Ignore disconnect so unwinding assertions in tests never deadlock.
            let _ = self.release_rx.lock().unwrap().recv();
            Ok(self.metadata.clone())
        }
    }

    struct SharedSaver<S>(Arc<S>);

    impl<S: ClipSaver> ClipSaver for SharedSaver<S> {
        fn save(
            &self,
            mpegts_bytes: &[u8],
            output_dir: &Path,
        ) -> Result<ClipMetadata, ClipazError> {
            self.0.save(mpegts_bytes, output_dir)
        }
    }

    fn test_config() -> Config {
        Config {
            buffer_duration: Duration::from_secs(30),
            max_buffer_bytes: 1024 * 1024,
            fps: 60,
            bitrate_kbps: 12_000,
            output_dir: PathBuf::from("test_clips"),
        }
    }

    #[test]
    fn reader_thread_ingests_chunks_into_buffer() {
        let stopped = Arc::new(AtomicBool::new(false));
        let (backend, stop_rx) = NotifyingFakeBackend::new(
            [
                FakeCaptureEvent::Chunk(b"chunk-1-".to_vec()),
                FakeCaptureEvent::Chunk(b"chunk-2".to_vec()),
            ],
            Arc::clone(&stopped),
        );

        let mut app = App::start(test_config(), backend, RecordingSaver::ok_default()).unwrap();

        stop_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader thread should reach EOF and stop backend");

        assert_eq!(
            app.stats(),
            BufferStats {
                total_bytes: b"chunk-1-chunk-2".len(),
                chunk_count: 2,
            }
        );
        assert!(app.last_error().is_none());

        app.shutdown();
        assert!(stopped.load(Ordering::Acquire));
    }

    #[test]
    fn save_clip_passes_snapshot_to_saver_and_returns_metadata() {
        let stopped = Arc::new(AtomicBool::new(false));
        let (backend, stop_rx) = NotifyingFakeBackend::new(
            [
                FakeCaptureEvent::Chunk(b"hello ".to_vec()),
                FakeCaptureEvent::Chunk(b"clipaz".to_vec()),
            ],
            Arc::clone(&stopped),
        );
        let expected_meta = ClipMetadata {
            path: PathBuf::from("custom_out/clip_20260101_000000_000.mp4"),
            bytes_written: 42,
        };
        let saver = Arc::new(RecordingSaver::with_results([Ok(expected_meta.clone())]));

        let cfg = Config {
            output_dir: PathBuf::from("custom_out"),
            ..test_config()
        };
        let mut app = App::start(cfg, backend, SharedSaver(Arc::clone(&saver))).unwrap();

        stop_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader thread should finish ingesting chunks");

        let meta = app.save_clip().expect("save_clip should succeed");
        assert_eq!(meta, expected_meta);

        let calls = saver.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].bytes, b"hello clipaz");
        assert_eq!(calls[0].output_dir, PathBuf::from("custom_out"));

        // Saving must not drain the ring buffer.
        assert_eq!(
            app.stats(),
            BufferStats {
                total_bytes: b"hello clipaz".len(),
                chunk_count: 2,
            }
        );

        app.shutdown();
    }

    #[test]
    fn save_clip_on_empty_buffer_returns_error_and_keeps_running() {
        let (backend, handle) = ChannelBackend::pair();
        let saver = Arc::new(RecordingSaver::ok_default());

        let mut app = App::start(test_config(), backend, SharedSaver(Arc::clone(&saver))).unwrap();

        // Wait until the reader thread is active and blocked on read #1 (buffer is empty).
        assert_eq!(
            handle
                .read_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            1
        );

        let err = app.save_clip().unwrap_err();
        assert!(
            matches!(err, ClipazError::EmptyBuffer),
            "expected ClipazError::EmptyBuffer, got {err:?}"
        );
        assert!(
            saver.calls().is_empty(),
            "saver should not be invoked when buffer is empty"
        );
        assert!(!handle.stopped.load(Ordering::Acquire));

        // Reader thread must still be running and able to ingest new chunks.
        handle.send(BackendCmd::Chunk(b"after-empty".to_vec()));
        assert_eq!(
            handle
                .read_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            2
        );

        let meta = app
            .save_clip()
            .expect("save_clip should succeed once chunks arrive");
        assert_eq!(meta.bytes_written, b"after-empty".len() as u64);
        assert_eq!(saver.calls().len(), 1);
        assert_eq!(saver.calls()[0].bytes, b"after-empty");

        handle.send(BackendCmd::Eof);
        app.shutdown();
    }

    #[test]
    fn save_clip_releases_buffer_lock_before_calling_saver() {
        let (backend, handle) = ChannelBackend::pair();
        let expected_meta = ClipMetadata {
            path: PathBuf::from("test_clips/clip_ok.mp4"),
            bytes_written: 5,
        };
        let (blocking_saver, save_entered_rx, release_save_tx) =
            BlockingSaver::new(expected_meta.clone());
        let blocking_saver = Arc::new(blocking_saver);

        let mut app = App::start(
            test_config(),
            backend,
            SharedSaver(Arc::clone(&blocking_saver)),
        )
        .unwrap();

        // Feed first chunk and wait for read #2 so we know chunk 1 is pushed into the buffer.
        assert_eq!(
            handle
                .read_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            1
        );
        handle.send(BackendCmd::Chunk(b"first".to_vec()));
        assert_eq!(
            handle
                .read_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            2
        );

        // Run save_clip on a scoped thread; pause inside ClipSaver::save while testing lock availability.
        let save_result = thread::scope(|scope| {
            // Move release_save_tx into scope so any assertion panic drops it and unblocks save_handle.
            let release_save_tx = release_save_tx;
            let save_handle = scope.spawn(|| app.save_clip());

            save_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("save_clip should invoke ClipSaver::save");

            // While save() is blocked, both the reader thread AND stats() must be able to lock ClipBuffer.
            handle.send(BackendCmd::Chunk(b"second".to_vec()));
            assert_eq!(
                handle
                    .read_entered_rx
                    .recv_timeout(Duration::from_secs(2))
                    .expect("reader thread must not block on buffer mutex during save()"),
                3
            );

            assert_eq!(
                app.stats(),
                BufferStats {
                    total_bytes: b"firstsecond".len(),
                    chunk_count: 2,
                }
            );

            release_save_tx.send(()).unwrap();
            save_handle.join().unwrap()
        });

        assert_eq!(save_result.unwrap(), expected_meta);
        assert_eq!(blocking_saver.saved_bytes(), b"first");

        handle.send(BackendCmd::Eof);
        app.shutdown();
    }

    #[test]
    fn shutdown_is_idempotent_and_joins_reader_thread() {
        let (backend, started_rx, stopped, reads) = ContinuousBackend::new();
        let cfg = Config {
            max_buffer_bytes: 256,
            ..test_config()
        };
        let mut app = App::start(cfg, backend, RecordingSaver::ok_default()).unwrap();

        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader thread should begin reading chunks");

        app.shutdown();
        assert!(stopped.load(Ordering::Acquire));

        let reads_after_first_shutdown = reads.load(Ordering::Acquire);
        assert!(reads_after_first_shutdown >= 1);

        // Second explicit shutdown is a safe no-op.
        app.shutdown();
        assert_eq!(reads.load(Ordering::Acquire), reads_after_first_shutdown);

        // Drop invokes shutdown a third time cleanly.
        drop(app);
        assert!(stopped.load(Ordering::Acquire));
    }

    #[test]
    fn backend_error_is_recorded_without_panicking() {
        let stopped = Arc::new(AtomicBool::new(false));
        let (backend, stop_rx) = NotifyingFakeBackend::new(
            [
                FakeCaptureEvent::Chunk(b"before-err".to_vec()),
                FakeCaptureEvent::Error(ClipazError::Io(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "gst stdout broken",
                ))),
            ],
            Arc::clone(&stopped),
        );

        let mut app = App::start(test_config(), backend, RecordingSaver::ok_default()).unwrap();

        stop_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader thread should stop backend after error");

        let recorded = app
            .last_error()
            .expect("unexpected backend error should be recorded");
        assert!(
            matches!(
                recorded,
                ClipazError::Io(err) if err.kind() == io::ErrorKind::BrokenPipe
            ),
            "expected BrokenPipe Io error, got {recorded:?}"
        );
        // Inspecting last_error is non-destructive.
        assert!(app.last_error().is_some());

        // Bytes captured prior to the error remain buffered.
        assert_eq!(
            app.stats(),
            BufferStats {
                total_bytes: b"before-err".len(),
                chunk_count: 1,
            }
        );

        app.shutdown();
        assert!(stopped.load(Ordering::Acquire));
    }

    #[test]
    fn start_rejects_invalid_config_without_spawning_reader() {
        let (backend, handle) = ChannelBackend::pair();
        let invalid = Config {
            max_buffer_bytes: 0,
            ..test_config()
        };

        let err = App::start(invalid, backend, RecordingSaver::ok_default()).unwrap_err();
        assert!(
            matches!(err, ClipazError::InvalidConfig(_)),
            "expected InvalidConfig, got {err:?}"
        );
        assert_eq!(handle.read_calls.load(Ordering::Acquire), 0);
        assert!(handle.stopped.load(Ordering::Acquire));
    }

    #[test]
    fn save_clip_propagates_saver_error_without_stopping_reader() {
        let (backend, handle) = ChannelBackend::pair();
        let saver = RecordingSaver::with_results([Err(ClipazError::SaveFailed {
            exit_code: Some(1),
            stderr: "remux failed".to_string(),
        })]);

        let mut app = App::start(test_config(), backend, saver).unwrap();

        assert_eq!(
            handle
                .read_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            1
        );
        handle.send(BackendCmd::Chunk(b"frame-1".to_vec()));
        assert_eq!(
            handle
                .read_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            2
        );

        let err = app.save_clip().unwrap_err();
        assert!(
            matches!(
                err,
                ClipazError::SaveFailed {
                    exit_code: Some(1),
                    ..
                }
            ),
            "expected SaveFailed, got {err:?}"
        );
        assert!(app.last_error().is_none());

        // Reader thread stays alive and ingests another chunk.
        handle.send(BackendCmd::Chunk(b"frame-2".to_vec()));
        assert_eq!(
            handle
                .read_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            3
        );
        assert_eq!(
            app.stats(),
            BufferStats {
                total_bytes: b"frame-1frame-2".len(),
                chunk_count: 2,
            }
        );

        handle.send(BackendCmd::Eof);
        app.shutdown();
    }

    #[test]
    fn drop_shuts_down_and_joins_reader_thread() {
        let (backend, started_rx, stopped, _reads) = ContinuousBackend::new();
        let cfg = Config {
            max_buffer_bytes: 256,
            ..test_config()
        };
        {
            let _app = App::start(cfg, backend, RecordingSaver::ok_default()).unwrap();
            started_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("reader thread should start");
        }
        assert!(stopped.load(Ordering::Acquire));
    }

    #[test]
    fn reader_enforces_config_max_buffer_bytes_cap() {
        let stopped = Arc::new(AtomicBool::new(false));
        let (backend, stop_rx) = NotifyingFakeBackend::new(
            [
                FakeCaptureEvent::Chunk(b"aaaa".to_vec()),
                FakeCaptureEvent::Chunk(b"bbbb".to_vec()),
                FakeCaptureEvent::Chunk(b"cc".to_vec()),
            ],
            Arc::clone(&stopped),
        );
        let cfg = Config {
            max_buffer_bytes: 6,
            ..test_config()
        };

        let mut app = App::start(cfg, backend, RecordingSaver::ok_default()).unwrap();

        stop_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader thread should reach EOF");

        assert_eq!(
            app.stats(),
            BufferStats {
                total_bytes: 6,
                chunk_count: 2,
            }
        );

        app.shutdown();
    }

    #[test]
    fn reader_caps_read_buffer_to_small_max_buffer_bytes() {
        let stopped = Arc::new(AtomicBool::new(false));
        let (backend, stop_rx) = NotifyingFakeBackend::new(
            [FakeCaptureEvent::Chunk(b"0123456789".to_vec())],
            Arc::clone(&stopped),
        );
        let saver = Arc::new(RecordingSaver::ok_default());
        let cfg = Config {
            max_buffer_bytes: 5,
            ..test_config()
        };

        let mut app = App::start(cfg, backend, SharedSaver(Arc::clone(&saver))).unwrap();

        stop_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader thread should reach EOF");

        assert_eq!(
            app.stats(),
            BufferStats {
                total_bytes: 5,
                chunk_count: 1,
            }
        );
        app.save_clip().expect("save_clip should succeed");
        assert_eq!(saver.calls()[0].bytes, b"56789");

        app.shutdown();
    }

    #[test]
    fn shutdown_interrupts_blocking_backend_via_stop_handle() {
        let (backend, handle) = ChannelBackend::pair();
        let mut app = App::start(test_config(), backend, RecordingSaver::ok_default()).unwrap();

        // Wait until the reader thread is actively blocked inside read_chunk().
        assert_eq!(
            handle
                .read_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            1
        );

        // Shutdown must invoke stop_handle() to unblock read_chunk() without manual EOF.
        app.shutdown();

        assert!(
            handle.interrupted.load(Ordering::Acquire),
            "shutdown should invoke backend stop_handle()"
        );
        assert!(
            !handle.timed_out.load(Ordering::Acquire),
            "blocking read_chunk should be woken by stop_handle(), not timeout"
        );
        assert!(handle.stopped.load(Ordering::Acquire));
        assert!(app.last_error().is_none());
    }

    #[test]
    fn backend_error_during_shutdown_is_not_recorded() {
        let (backend, handle) =
            ChannelBackend::pair_with_interrupt(InterruptOutcome::Error(ClipazError::Io(
                io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed on kill"),
            )));
        let mut app = App::start(test_config(), backend, RecordingSaver::ok_default()).unwrap();

        assert_eq!(
            handle
                .read_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            1
        );

        app.shutdown();

        assert!(handle.interrupted.load(Ordering::Acquire));
        assert!(!handle.timed_out.load(Ordering::Acquire));
        assert!(
            app.last_error().is_none(),
            "teardown error after shutdown should not be recorded as an unexpected error"
        );
    }

    #[test]
    fn chunk_returned_after_shutdown_is_not_buffered() {
        let (backend, handle) =
            ChannelBackend::pair_with_interrupt(InterruptOutcome::Chunk(b"stale".to_vec()));
        let mut app = App::start(test_config(), backend, RecordingSaver::ok_default()).unwrap();

        assert_eq!(
            handle
                .read_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            1
        );

        app.shutdown();

        assert!(handle.interrupted.load(Ordering::Acquire));
        assert!(!handle.timed_out.load(Ordering::Acquire));
        assert_eq!(
            app.stats(),
            BufferStats {
                total_bytes: 0,
                chunk_count: 0,
            }
        );
    }

    #[test]
    fn oversized_read_count_records_invalid_data_error_without_panicking() {
        struct BogusLenBackend {
            stop_tx: Option<mpsc::Sender<()>>,
        }

        impl CaptureBackend for BogusLenBackend {
            fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, ClipazError> {
                Ok(buf.len() + 1)
            }

            fn stop(&mut self) {
                if let Some(tx) = self.stop_tx.take() {
                    let _ = tx.send(());
                }
            }
        }

        let (stop_tx, stop_rx) = mpsc::channel();
        let backend = BogusLenBackend {
            stop_tx: Some(stop_tx),
        };
        let mut app = App::start(test_config(), backend, RecordingSaver::ok_default()).unwrap();

        stop_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader thread should stop backend after invalid read count");

        let err = app
            .last_error()
            .expect("oversized read count should record an error");
        assert!(
            matches!(
                err,
                ClipazError::Io(io_err) if io_err.kind() == io::ErrorKind::InvalidData
            ),
            "expected InvalidData Io error, got {err:?}"
        );

        app.shutdown();
    }

    #[test]
    fn is_capturing_turns_false_after_eof_and_after_error() {
        // Case 1: clean EOF ends the reader thread.
        let (backend, handle) = ChannelBackend::pair();
        let mut app = App::start(test_config(), backend, RecordingSaver::ok_default()).unwrap();
        assert_eq!(
            handle
                .read_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            1
        );
        assert!(app.is_capturing());

        handle.send(BackendCmd::Eof);
        handle
            .stop_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader thread should stop after EOF");
        assert!(!app.is_capturing());
        assert!(app.last_error().is_none());
        app.shutdown();
        assert!(!app.is_capturing());

        // Case 2: backend error ends the reader thread and records last_error.
        let (backend, handle) = ChannelBackend::pair();
        let mut app = App::start(test_config(), backend, RecordingSaver::ok_default()).unwrap();
        assert_eq!(
            handle
                .read_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            1
        );
        assert!(app.is_capturing());

        handle.send(BackendCmd::Error(ClipazError::CaptureStart(
            "ddagrab lost desktop".to_string(),
        )));
        handle
            .stop_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader thread should stop after error");
        assert!(!app.is_capturing());
        assert!(
            matches!(app.last_error(), Some(ClipazError::CaptureStart(msg)) if msg.contains("ddagrab lost desktop")),
            "expected recorded CaptureStart error, got {:?}",
            app.last_error()
        );
        app.shutdown();
        assert!(!app.is_capturing());

        // Case 3: explicit shutdown turns is_capturing false.
        let (backend, handle) = ChannelBackend::pair();
        let mut app = App::start(test_config(), backend, RecordingSaver::ok_default()).unwrap();
        assert_eq!(
            handle
                .read_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .unwrap(),
            1
        );
        assert!(app.is_capturing());
        app.shutdown();
        assert!(!app.is_capturing());
    }

    #[test]
    fn is_capturing_turns_false_after_reader_panic() {
        struct PanickingBackend {
            dropped_tx: Option<mpsc::Sender<()>>,
        }

        impl CaptureBackend for PanickingBackend {
            fn read_chunk(&mut self, _buf: &mut [u8]) -> Result<usize, ClipazError> {
                panic!("simulated backend panic");
            }

            fn stop(&mut self) {}
        }

        impl Drop for PanickingBackend {
            fn drop(&mut self) {
                if let Some(tx) = self.dropped_tx.take() {
                    let _ = tx.send(());
                }
            }
        }

        let (dropped_tx, dropped_rx) = mpsc::channel();
        let backend = PanickingBackend {
            dropped_tx: Some(dropped_tx),
        };
        let mut app = App::start(test_config(), backend, RecordingSaver::ok_default()).unwrap();

        // `CapturingGuard` drops before the `backend` parameter on unwind, so
        // receiving on `dropped_rx` guarantees `capturing` is already `false`.
        dropped_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("panicking reader thread should unwind and drop backend");
        assert!(!app.is_capturing());
        app.shutdown();
        assert!(!app.is_capturing());
    }

    #[test]
    fn app_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<App<FfmpegSaver>>();
    }
}
