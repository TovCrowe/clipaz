use std::collections::VecDeque;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::app::App;
use crate::error::ClipazError;
use crate::saver::ClipSaver;
use crate::settings::Settings;

/// Interval between periodic engine ticks on the background thread.
pub const TICK_INTERVAL: Duration = Duration::from_millis(500);

/// Delay between reconnect attempts when capture ends while recording on platforms
/// with reconnect enabled.
pub const RECONNECT_INTERVAL: Duration = Duration::from_secs(2);

/// Commands processed sequentially by the capture engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Stop any running capture and start a new session with these settings.
    Start(Settings),
    /// Stop capture (or cancel reconnecting) and transition to [`State::Stopped`].
    Stop,
    /// Save whatever is currently buffered without changing [`State`].
    Save,
    /// Finish any in-progress save, stop capture, and end the engine loop.
    Quit,
}

/// Lifecycle state of the capture engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    /// Capture is idle.
    Stopped,
    /// Capture is starting and waiting for the first encoded bytes.
    Starting,
    /// Capture is actively buffering encoded bytes.
    Recording,
    /// Capture ended unexpectedly while recording and is retrying periodically.
    Reconnecting(String),
    /// Capture failed to start, ended before producing bytes, or ended with reconnect off.
    Failed(String),
}

/// Point-in-time engine status rendered by the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// Current lifecycle state.
    pub state: State,
    /// Number of encoded bytes currently held in the ring buffer.
    pub buffered_bytes: usize,
    /// Outcome of the most recent [`Command::Save`], if any.
    pub last_save: Option<Result<PathBuf, String>>,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            state: State::Stopped,
            buffered_bytes: 0,
            last_save: None,
        }
    }
}

/// Notification emitted by [`Engine`] whenever status changes or a save finishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// Status changed for a reason other than a save completing.
    Changed,
    /// A [`Command::Save`] succeeded.
    Saved,
    /// A [`Command::Save`] failed (including when nothing was buffered).
    SaveFailed,
}

struct ReconnectState {
    retry_since: Instant,
    /// `true` when `Engine::app` holds the new retry capture attempt; `false` while
    /// `Engine::app` still holds the previous stopped capture (whose buffer stays
    /// saveable until the first retry replaces it) or `None`.
    attempt_active: bool,
}

/// Synchronous state machine owning the active [`App`] and coordinating start,
/// stop, save, reconnect, and quit transitions.
///
/// The background thread in [`EngineHandle`] calls [`Self::handle`] on each
/// incoming [`Command`] and [`Self::tick`] every [`TICK_INTERVAL`]. Tests can
/// drive `handle` and `tick` directly with injected [`Instant`] timestamps.
pub struct Engine<S, F, E> {
    start_app: F,
    on_event: E,
    reconnect_enabled: bool,
    status: Status,
    shared_status: Arc<Mutex<Status>>,
    app: Option<App<S>>,
    active_settings: Option<Settings>,
    reconnect: Option<ReconnectState>,
    quit: bool,
}

impl<S, F, E> fmt::Debug for Engine<S, F, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Engine")
            .field("reconnect_enabled", &self.reconnect_enabled)
            .field("status", &self.status)
            .field("has_app", &self.app.is_some())
            .field("reconnecting", &self.reconnect.is_some())
            .field("quit", &self.quit)
            .finish_non_exhaustive()
    }
}

impl<S, F, E> Engine<S, F, E>
where
    S: ClipSaver,
    F: FnMut(&Settings) -> Result<App<S>, ClipazError>,
    E: FnMut(Event),
{
    /// Creates a new idle engine.
    ///
    /// - `start_app`: constructs a running [`App`] from [`Settings`].
    /// - `on_event`: invoked after every status update (`Saved` / `SaveFailed` for
    ///   saves, `Changed` for all other status transitions).
    /// - `reconnect`: when `true` (Windows), capture ending while [`State::Recording`]
    ///   enters [`State::Reconnecting`] and retries every [`RECONNECT_INTERVAL`]; when
    ///   `false` (Linux), it enters [`State::Failed`].
    pub fn new(start_app: F, on_event: E, reconnect: bool) -> Self {
        let status = Status::default();
        let shared_status = Arc::new(Mutex::new(status.clone()));
        Self {
            start_app,
            on_event,
            reconnect_enabled: reconnect,
            status,
            shared_status,
            app: None,
            active_settings: None,
            reconnect: None,
            quit: false,
        }
    }

    /// Returns the engine's current [`Status`].
    pub fn status(&self) -> &Status {
        &self.status
    }

    /// Returns a thread-safe handle to the mirrored [`Status`] updated before
    /// every [`Event`] callback.
    pub fn shared_status(&self) -> Arc<Mutex<Status>> {
        Arc::clone(&self.shared_status)
    }

    /// Returns `true` once [`Command::Quit`] has been handled.
    pub fn is_quit(&self) -> bool {
        self.quit
    }

    /// Processes a single [`Command`] synchronously.
    pub fn handle(&mut self, cmd: Command) {
        if self.quit {
            return;
        }
        match cmd {
            Command::Start(settings) => self.handle_start(settings),
            Command::Stop => self.handle_stop(),
            Command::Save => self.handle_save(),
            Command::Quit => self.handle_quit(),
        }
    }

    /// Advances capture liveness monitoring and reconnect timers using the
    /// caller-supplied timestamp `now`.
    pub fn tick(&mut self, now: Instant) {
        if self.quit {
            return;
        }

        match self.status.state {
            State::Stopped | State::Failed(_) => {}
            State::Starting => self.tick_starting(now),
            State::Recording => self.tick_recording(now),
            State::Reconnecting(_) => self.tick_reconnecting(now),
        }
    }

    fn handle_start(&mut self, settings: Settings) {
        self.stop_capture();
        self.active_settings = Some(settings.clone());

        // Publish `Starting` before invoking `start_app`, which may block (e.g.
        // on the Linux ScreenCast picker or Windows encoder probe).
        self.set_state_and_bytes(State::Starting, 0);

        match (self.start_app)(&settings) {
            Ok(app) => {
                self.app = Some(app);
            }
            Err(err) => {
                self.active_settings = None;
                self.set_state_and_bytes(State::Failed(err.to_string()), 0);
            }
        }
    }

    fn handle_stop(&mut self) {
        self.stop_capture();
        self.set_state_and_bytes(State::Stopped, 0);
    }

    fn handle_save(&mut self) {
        let save_result = match self.app.as_ref() {
            Some(app) => {
                let result = app.save_clip();
                self.status.buffered_bytes = app.stats().total_bytes;
                result
            }
            None => Err(ClipazError::EmptyBuffer),
        };

        match save_result {
            Ok(meta) => {
                self.status.last_save = Some(Ok(meta.path));
                self.sync_and_notify(Event::Saved);
            }
            Err(err) => {
                self.status.last_save = Some(Err(err.to_string()));
                self.sync_and_notify(Event::SaveFailed);
            }
        }
    }

    fn handle_quit(&mut self) {
        self.stop_capture();
        self.quit = true;
        self.set_state_and_bytes(State::Stopped, 0);
    }

    fn tick_starting(&mut self, now: Instant) {
        let Some(app) = self.app.as_ref() else {
            return;
        };
        // Read `is_capturing()` (Acquire) before `stats()` so that observing
        // `false` guarantees the final chunk pushed before reader exit is visible.
        let capturing = app.is_capturing();
        let bytes = app.stats().total_bytes;

        if bytes > 0 {
            if capturing {
                self.set_state_and_bytes(State::Recording, bytes);
            } else {
                // Bytes arrived and capture stopped before the first tick ran.
                let reason = capture_end_reason(app);
                self.enter_capture_ended_while_recording(reason, bytes, now);
            }
            return;
        }

        if !capturing {
            let reason = capture_end_reason(app);
            self.stop_capture();
            self.set_state_and_bytes(State::Failed(reason), 0);
        }
    }

    fn tick_recording(&mut self, now: Instant) {
        let Some(app) = self.app.as_ref() else {
            return;
        };
        // Read `is_capturing()` (Acquire) before `stats()` so final buffered bytes
        // are never understated if the reader thread exits concurrently.
        let capturing = app.is_capturing();
        let bytes = app.stats().total_bytes;

        if capturing {
            if self.status.buffered_bytes != bytes {
                self.status.buffered_bytes = bytes;
                self.sync_and_notify(Event::Changed);
            }
            return;
        }

        let reason = capture_end_reason(app);
        self.enter_capture_ended_while_recording(reason, bytes, now);
    }

    fn tick_reconnecting(&mut self, now: Instant) {
        let attempt_active = self
            .reconnect
            .as_ref()
            .is_some_and(|state| state.attempt_active);

        if attempt_active && let Some(app) = self.app.as_ref() {
            // Read `is_capturing()` (Acquire) before `stats()` so any bytes
            // written just before a retry exits are preserved.
            let capturing = app.is_capturing();
            let bytes = app.stats().total_bytes;

            if bytes > 0 {
                if capturing {
                    self.reconnect = None;
                    self.set_state_and_bytes(State::Recording, bytes);
                } else {
                    let reason = capture_end_reason(app);
                    if let Some(app) = self.app.as_mut() {
                        app.shutdown();
                    }
                    if let Some(state) = self.reconnect.as_mut() {
                        state.attempt_active = false;
                        state.retry_since = now;
                    }
                    self.set_state_and_bytes(State::Reconnecting(reason), bytes);
                }
                return;
            }

            if capturing {
                return;
            }

            // Retry exited before producing any bytes; clean it up and keep reconnecting.
            let reason = capture_end_reason(app);
            if let Some(mut app) = self.app.take() {
                app.shutdown();
            }
            if let Some(state) = self.reconnect.as_mut() {
                state.attempt_active = false;
            }
            self.set_state_and_bytes(State::Reconnecting(reason), 0);
        }

        let due = self.reconnect.as_ref().is_some_and(|state| {
            now.saturating_duration_since(state.retry_since) >= RECONNECT_INTERVAL
        });
        if !due {
            return;
        }

        let Some(settings) = self.active_settings.clone() else {
            return;
        };

        // First retry replaces the old buffer.
        if let Some(mut old_app) = self.app.take() {
            old_app.shutdown();
        }

        match (self.start_app)(&settings) {
            Ok(new_app) => {
                self.app = Some(new_app);
                if let Some(state) = self.reconnect.as_mut() {
                    state.attempt_active = true;
                    state.retry_since = now;
                }
                if self.status.buffered_bytes != 0 {
                    self.status.buffered_bytes = 0;
                    self.sync_and_notify(Event::Changed);
                }
            }
            Err(err) => {
                self.reconnect = None;
                self.active_settings = None;
                self.set_state_and_bytes(State::Failed(err.to_string()), 0);
            }
        }
    }

    fn enter_capture_ended_while_recording(&mut self, reason: String, bytes: usize, now: Instant) {
        // Reap the finished reader thread while retaining `self.app` so its
        // buffered bytes remain saveable (until the first retry or Stop/Start/Quit).
        if let Some(app) = self.app.as_mut() {
            app.shutdown();
        }

        if self.reconnect_enabled && self.active_settings.is_some() {
            self.reconnect = Some(ReconnectState {
                retry_since: now,
                attempt_active: false,
            });
            self.set_state_and_bytes(State::Reconnecting(reason), bytes);
        } else {
            self.reconnect = None;
            self.active_settings = None;
            self.set_state_and_bytes(State::Failed(reason), bytes);
        }
    }

    fn stop_capture(&mut self) {
        if let Some(mut app) = self.app.take() {
            app.shutdown();
        }
        self.reconnect = None;
        self.active_settings = None;
    }

    fn set_state_and_bytes(&mut self, state: State, buffered_bytes: usize) {
        if self.status.state != state || self.status.buffered_bytes != buffered_bytes {
            self.status.state = state;
            self.status.buffered_bytes = buffered_bytes;
            self.sync_and_notify(Event::Changed);
        }
    }

    fn sync_and_notify(&mut self, event: Event) {
        {
            let mut guard = self
                .shared_status
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *guard = self.status.clone();
        }
        (self.on_event)(event);
    }
}

fn capture_end_reason<S>(app: &App<S>) -> String {
    app.last_error()
        .map(ToString::to_string)
        .unwrap_or_else(|| ClipazError::CaptureStopped.to_string())
}

/// Maximum time shutdown waits for an engine still in [`State::Starting`] before
/// giving up (e.g. if an open Linux screen picker is blocking capture startup).
pub const STARTING_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(20);

/// Polling quantum used while checking whether an exiting engine is still in [`State::Starting`].
const SHUTDOWN_POLL_SLICE: Duration = Duration::from_millis(50);

struct FinishedGuard(Arc<(Mutex<bool>, Condvar)>);

impl Drop for FinishedGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        let mut done = lock.lock().unwrap_or_else(PoisonError::into_inner);
        *done = true;
        cvar.notify_all();
    }
}

/// Handle to a background thread running an [`Engine`].
pub struct EngineHandle {
    tx: mpsc::Sender<Command>,
    status: Arc<Mutex<Status>>,
    finished: Arc<(Mutex<bool>, Condvar)>,
    quit_requested: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl fmt::Debug for EngineHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EngineHandle")
            .field("status", &self.status())
            .field("running", &self.thread.is_some())
            .finish()
    }
}

impl EngineHandle {
    /// Spawns the dedicated `clipaz-engine` thread driving [`Engine::handle`] on
    /// incoming commands and [`Engine::tick`] every [`TICK_INTERVAL`].
    ///
    /// # Errors
    /// Returns [`ClipazError::Io`] if spawning the engine thread fails.
    pub fn spawn<S, F, E>(start_app: F, on_event: E, reconnect: bool) -> Result<Self, ClipazError>
    where
        S: ClipSaver + 'static,
        F: FnMut(&Settings) -> Result<App<S>, ClipazError> + Send + 'static,
        E: FnMut(Event) + Send + 'static,
    {
        let engine = Engine::new(start_app, on_event, reconnect);
        let status = engine.shared_status();
        let finished = Arc::new((Mutex::new(false), Condvar::new()));
        let finished_in_thread = Arc::clone(&finished);
        let quit_requested = Arc::new(AtomicBool::new(false));
        let quit_in_thread = Arc::clone(&quit_requested);
        let (tx, rx) = mpsc::channel();

        let thread = thread::Builder::new()
            .name("clipaz-engine".to_string())
            .spawn(move || {
                let _guard = FinishedGuard(finished_in_thread);
                run_engine_loop(engine, rx, &quit_in_thread);
            })?;

        Ok(Self {
            tx,
            status,
            finished,
            quit_requested,
            thread: Some(thread),
        })
    }

    /// Returns a cloneable [`mpsc::Sender`] for dispatching [`Command`]s from the
    /// UI, signal watcher, or global hotkey callback.
    pub fn sender(&self) -> mpsc::Sender<Command> {
        self.tx.clone()
    }

    /// Sends a [`Command`] to the engine thread. Returns `false` if the thread
    /// has already exited.
    pub fn send(&self, cmd: Command) -> bool {
        self.tx.send(cmd).is_ok()
    }

    /// Returns a snapshot of the engine's latest [`Status`] without blocking on
    /// capture or saving.
    pub fn status(&self) -> Status {
        self.status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Returns the shared status mutex so callers (such as the window) can read
    /// status independently of the owner responsible for shutdown.
    pub fn shared_status(&self) -> Arc<Mutex<Status>> {
        Arc::clone(&self.status)
    }

    /// Sends [`Command::Quit`] and waits for the engine thread to finish any
    /// in-progress save, stop capture, and exit.
    ///
    /// Safe to call multiple times; also invoked automatically on [`Drop`].
    pub fn shutdown(&mut self) {
        self.quit_requested.store(true, Ordering::Release);
        let _ = self.tx.send(Command::Quit);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }

    /// Sends [`Command::Quit`] and waits for the engine thread to exit, waiting as
    /// long as any save needs and only giving up after `starting_timeout` if the
    /// engine remains stuck in [`State::Starting`].
    ///
    /// Returns `true` if the engine thread exited cleanly, or `false` if shutdown
    /// gave up while capture was still `Starting` (detaching the blocked thread so
    /// [`Drop`] will not hang).
    pub fn shutdown_with_starting_timeout(&mut self, starting_timeout: Duration) -> bool {
        self.quit_requested.store(true, Ordering::Release);
        let _ = self.tx.send(Command::Quit);

        let (lock, cvar) = &*self.finished;
        if self.thread.is_none() {
            return *lock.lock().unwrap_or_else(PoisonError::into_inner);
        }

        let mut starting_since: Option<Instant> = None;

        loop {
            let is_starting = {
                let guard = self.status.lock().unwrap_or_else(PoisonError::into_inner);
                matches!(guard.state, State::Starting)
            };

            let guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
            if *guard {
                break;
            }

            let wait_step = if is_starting {
                let since = *starting_since.get_or_insert_with(Instant::now);
                let elapsed = Instant::now().saturating_duration_since(since);
                if elapsed >= starting_timeout {
                    drop(guard);
                    // Detach the blocked thread so `Drop` will not block forever.
                    let _ = self.thread.take();
                    return false;
                }
                starting_timeout
                    .saturating_sub(elapsed)
                    .min(SHUTDOWN_POLL_SLICE)
            } else {
                starting_since = None;
                SHUTDOWN_POLL_SLICE
            };

            let (guard, _) = cvar
                .wait_timeout(guard, wait_step)
                .unwrap_or_else(PoisonError::into_inner);
            if *guard {
                break;
            }
        }

        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        true
    }
}

impl Drop for EngineHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_engine_loop<S, F, E>(
    engine: Engine<S, F, E>,
    rx: mpsc::Receiver<Command>,
    quit_requested: &AtomicBool,
) where
    S: ClipSaver,
    F: FnMut(&Settings) -> Result<App<S>, ClipazError>,
    E: FnMut(Event),
{
    run_engine_loop_with(engine, rx, TICK_INTERVAL, Instant::now, quit_requested);
}

fn start_is_superseded(pending: &VecDeque<Command>, quit_requested: &AtomicBool) -> bool {
    if quit_requested.load(Ordering::Acquire) {
        return true;
    }
    for queued in pending {
        match queued {
            Command::Start(_) | Command::Stop => return true,
            Command::Save => return false,
            Command::Quit => {}
        }
    }
    false
}

fn run_engine_loop_with<S, F, E, C>(
    mut engine: Engine<S, F, E>,
    rx: mpsc::Receiver<Command>,
    tick_interval: Duration,
    mut now: C,
    quit_requested: &AtomicBool,
) where
    S: ClipSaver,
    F: FnMut(&Settings) -> Result<App<S>, ClipazError>,
    E: FnMut(Event),
    C: FnMut() -> Instant,
{
    let mut last_tick = now();
    let mut pending: VecDeque<Command> = VecDeque::new();

    while !engine.is_quit() {
        let next_cmd = if let Some(cmd) = pending.pop_front() {
            Some(cmd)
        } else {
            let elapsed = now().saturating_duration_since(last_tick);
            let timeout = tick_interval.saturating_sub(elapsed);
            match rx.recv_timeout(timeout) {
                Ok(cmd) => Some(cmd),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let tick_now = now();
                    engine.tick(tick_now);
                    last_tick = tick_now;
                    None
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    engine.handle(Command::Quit);
                    break;
                }
            }
        };

        if let Some(cmd) = next_cmd {
            if matches!(cmd, Command::Start(_)) {
                while let Ok(queued) = rx.try_recv() {
                    pending.push_back(queued);
                }
                if start_is_superseded(&pending, quit_requested) {
                    continue;
                }
            }

            engine.handle(cmd);
            if !engine.is_quit() {
                let after_cmd = now();
                if after_cmd.saturating_duration_since(last_tick) >= tick_interval {
                    engine.tick(after_cmd);
                    last_tick = after_cmd;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex, mpsc};

    use super::*;
    use crate::capture::{CaptureBackend, StopHandle};
    use crate::saver::ClipMetadata;

    enum BackendCmd {
        Chunk(Vec<u8>),
        Eof,
        Error(ClipazError),
    }

    struct ChannelState {
        queue: VecDeque<BackendCmd>,
        interrupted: bool,
    }

    struct ControlledBackend {
        state: Arc<(Mutex<ChannelState>, Condvar)>,
        read_entered: mpsc::Sender<usize>,
        stop_tx: Option<mpsc::Sender<()>>,
        stopped: Arc<AtomicBool>,
        read_calls: Arc<AtomicUsize>,
    }

    struct BackendHandle {
        state: Arc<(Mutex<ChannelState>, Condvar)>,
        read_entered_rx: mpsc::Receiver<usize>,
        stop_rx: mpsc::Receiver<()>,
        stopped: Arc<AtomicBool>,
    }

    impl BackendHandle {
        fn wait_read(&self, expected_call: usize) {
            let n = self
                .read_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("backend should enter read_chunk");
            assert_eq!(n, expected_call);
        }

        fn push_chunk(&self, data: &[u8], next_read_call: usize) {
            self.send(BackendCmd::Chunk(data.to_vec()));
            // Waiting for the next read guarantees the chunk has been pushed into ClipBuffer.
            self.wait_read(next_read_call);
        }

        fn end_with_error(&self, err: ClipazError) {
            self.send(BackendCmd::Error(err));
            self.stop_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("reader thread should stop after backend error");
        }

        fn end_with_eof(&self) {
            self.send(BackendCmd::Eof);
            self.stop_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("reader thread should stop after backend EOF");
        }

        fn is_stopped(&self) -> bool {
            self.stopped.load(Ordering::Acquire)
        }

        fn send(&self, cmd: BackendCmd) {
            let (lock, cvar) = &*self.state;
            let mut state = lock.lock().unwrap();
            state.queue.push_back(cmd);
            cvar.notify_all();
        }
    }

    impl ControlledBackend {
        fn pair() -> (Self, BackendHandle) {
            let state = Arc::new((
                Mutex::new(ChannelState {
                    queue: VecDeque::new(),
                    interrupted: false,
                }),
                Condvar::new(),
            ));
            let (read_entered, read_entered_rx) = mpsc::channel();
            let (stop_tx, stop_rx) = mpsc::channel();
            let stopped = Arc::new(AtomicBool::new(false));
            let read_calls = Arc::new(AtomicUsize::new(0));

            (
                Self {
                    state: Arc::clone(&state),
                    read_entered,
                    stop_tx: Some(stop_tx),
                    stopped: Arc::clone(&stopped),
                    read_calls,
                },
                BackendHandle {
                    state,
                    read_entered_rx,
                    stop_rx,
                    stopped,
                },
            )
        }
    }

    impl CaptureBackend for ControlledBackend {
        fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, ClipazError> {
            let call_num = self.read_calls.fetch_add(1, Ordering::AcqRel) + 1;
            let _ = self.read_entered.send(call_num);

            let (lock, cvar) = &*self.state;
            let mut state = lock.lock().unwrap();
            while state.queue.is_empty() && !state.interrupted {
                let (guard, wait_res) = cvar.wait_timeout(state, Duration::from_secs(2)).unwrap();
                state = guard;
                if wait_res.timed_out() {
                    return Ok(0);
                }
            }

            match state.queue.pop_front() {
                Some(BackendCmd::Chunk(data)) => {
                    let len = data.len().min(buf.len());
                    buf[..len].copy_from_slice(&data[..len]);
                    Ok(len)
                }
                Some(BackendCmd::Eof) | None => Ok(0),
                Some(BackendCmd::Error(err)) => Err(err),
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
            Some(Arc::new(move || {
                let (lock, cvar) = &*state;
                let mut guard = lock.lock().unwrap();
                guard.interrupted = true;
                cvar.notify_all();
            }))
        }
    }

    impl Drop for ControlledBackend {
        fn drop(&mut self) {
            self.stop();
        }
    }

    struct TestSaver {
        calls: Mutex<Vec<Vec<u8>>>,
        results: Mutex<VecDeque<Result<ClipMetadata, ClipazError>>>,
    }

    impl TestSaver {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                results: Mutex::new(VecDeque::new()),
            })
        }

        fn push_result(&self, res: Result<ClipMetadata, ClipazError>) {
            self.results.lock().unwrap().push_back(res);
        }

        fn calls(&self) -> Vec<Vec<u8>> {
            self.calls.lock().unwrap().clone()
        }
    }

    struct SharedSaver(Arc<TestSaver>);

    impl ClipSaver for SharedSaver {
        fn save(
            &self,
            mpegts_bytes: &[u8],
            output_dir: &Path,
        ) -> Result<ClipMetadata, ClipazError> {
            self.0.calls.lock().unwrap().push(mpegts_bytes.to_vec());
            if let Some(res) = self.0.results.lock().unwrap().pop_front() {
                return res;
            }
            Ok(ClipMetadata {
                path: output_dir.join("clip_saved.mp4"),
                bytes_written: mpegts_bytes.len() as u64,
            })
        }
    }

    enum StartPlan {
        Live(ControlledBackend),
        Error(ClipazError),
    }

    struct TestHarness {
        starts: Arc<Mutex<Vec<Settings>>>,
        events: Arc<Mutex<Vec<Event>>>,
        saver: Arc<TestSaver>,
    }

    type BoxedStarter = Box<dyn FnMut(&Settings) -> Result<App<SharedSaver>, ClipazError>>;
    type BoxedEventFn = Box<dyn FnMut(Event)>;
    type TestEngine = Engine<SharedSaver, BoxedStarter, BoxedEventFn>;

    impl TestHarness {
        fn new(plans: Vec<StartPlan>, reconnect: bool) -> (Self, TestEngine) {
            let starts = Arc::new(Mutex::new(Vec::new()));
            let events = Arc::new(Mutex::new(Vec::new()));
            let saver = TestSaver::new();
            let mut queue: VecDeque<StartPlan> = plans.into();

            let starts_cb = Arc::clone(&starts);
            let saver_cb = Arc::clone(&saver);
            let starter: BoxedStarter = Box::new(move |settings: &Settings| {
                starts_cb.lock().unwrap().push(settings.clone());
                match queue.pop_front() {
                    Some(StartPlan::Live(backend)) => App::start(
                        settings.to_config(),
                        backend,
                        SharedSaver(Arc::clone(&saver_cb)),
                    ),
                    Some(StartPlan::Error(err)) => Err(err),
                    None => Err(ClipazError::CaptureStart(
                        "unexpected extra start_app call".to_string(),
                    )),
                }
            });

            let events_cb = Arc::clone(&events);
            let on_event: BoxedEventFn = Box::new(move |ev: Event| {
                events_cb.lock().unwrap().push(ev);
            });

            let engine = Engine::new(starter, on_event, reconnect);
            (
                Self {
                    starts,
                    events,
                    saver,
                },
                engine,
            )
        }

        fn start_count(&self) -> usize {
            self.starts.lock().unwrap().len()
        }

        fn starts(&self) -> Vec<Settings> {
            self.starts.lock().unwrap().clone()
        }

        fn take_events(&self) -> Vec<Event> {
            std::mem::take(&mut *self.events.lock().unwrap())
        }
    }

    fn test_settings() -> Settings {
        Settings {
            output_dir: PathBuf::from("test_clips"),
            ..Settings::default()
        }
    }

    #[test]
    fn start_becomes_recording_on_first_bytes() {
        let (backend, handle) = ControlledBackend::pair();
        let (harness, mut engine) = TestHarness::new(vec![StartPlan::Live(backend)], true);
        let t0 = Instant::now();

        assert_eq!(engine.status().state, State::Stopped);
        assert_eq!(engine.status().buffered_bytes, 0);

        engine.handle(Command::Start(test_settings()));
        handle.wait_read(1);
        assert_eq!(engine.status().state, State::Starting);
        assert_eq!(engine.status().buffered_bytes, 0);
        assert_eq!(harness.take_events(), vec![Event::Changed]);

        // Tick before any bytes arrive keeps Starting without extra notifications.
        engine.tick(t0);
        assert_eq!(engine.status().state, State::Starting);
        assert!(harness.take_events().is_empty());

        // First bytes transition Starting -> Recording.
        handle.push_chunk(b"first-frame", 2);
        engine.tick(t0 + Duration::from_millis(500));
        assert_eq!(engine.status().state, State::Recording);
        assert_eq!(engine.status().buffered_bytes, b"first-frame".len());
        assert_eq!(harness.take_events(), vec![Event::Changed]);

        // Subsequent bytes update buffered_bytes and emit Changed.
        handle.push_chunk(b"-more", 3);
        engine.tick(t0 + Duration::from_secs(1));
        assert_eq!(engine.status().state, State::Recording);
        assert_eq!(engine.status().buffered_bytes, b"first-frame-more".len());
        assert_eq!(harness.take_events(), vec![Event::Changed]);

        // No-op tick when buffered_bytes is unchanged emits no event.
        engine.tick(t0 + Duration::from_millis(1500));
        assert!(harness.take_events().is_empty());

        engine.handle(Command::Quit);
    }

    #[test]
    fn capture_ending_before_first_bytes_fails() {
        // Even with reconnect enabled, dying before first bytes must fail (not reconnect).
        let (backend, handle) = ControlledBackend::pair();
        let (harness, mut engine) = TestHarness::new(vec![StartPlan::Live(backend)], true);
        let t0 = Instant::now();

        engine.handle(Command::Start(test_settings()));
        handle.wait_read(1);
        assert_eq!(engine.status().state, State::Starting);
        harness.take_events();

        handle.end_with_error(ClipazError::CaptureStart("invalid monitor 9".to_string()));
        engine.tick(t0);

        match &engine.status().state {
            State::Failed(reason) => {
                assert!(
                    reason.contains("invalid monitor 9"),
                    "expected error detail in Failed reason, got: {reason}"
                );
            }
            other => panic!("expected State::Failed, got {other:?}"),
        }
        assert_eq!(engine.status().buffered_bytes, 0);
        assert_eq!(harness.take_events(), vec![Event::Changed]);

        // Advancing well past 2 seconds must not retry.
        engine.tick(t0 + Duration::from_secs(10));
        assert_eq!(harness.start_count(), 1);
        assert!(matches!(engine.status().state, State::Failed(_)));

        // Also verify clean EOF before first bytes fails cleanly.
        let (backend_eof, handle_eof) = ControlledBackend::pair();
        let (harness_eof, mut engine_eof) =
            TestHarness::new(vec![StartPlan::Live(backend_eof)], true);
        engine_eof.handle(Command::Start(test_settings()));
        handle_eof.wait_read(1);
        handle_eof.end_with_eof();
        engine_eof.tick(t0);
        assert!(matches!(engine_eof.status().state, State::Failed(_)));
        engine_eof.tick(t0 + Duration::from_secs(10));
        assert_eq!(harness_eof.start_count(), 1);
    }

    #[test]
    fn capture_ending_while_recording_reconnects_every_two_seconds() {
        let (b1, h1) = ControlledBackend::pair();
        let (b2, h2) = ControlledBackend::pair();
        let (b3, h3) = ControlledBackend::pair();
        let (harness, mut engine) = TestHarness::new(
            vec![
                StartPlan::Live(b1),
                StartPlan::Live(b2),
                StartPlan::Live(b3),
            ],
            true,
        );
        let t0 = Instant::now();

        engine.handle(Command::Start(test_settings()));
        h1.wait_read(1);
        h1.push_chunk(b"live", 2);
        engine.tick(t0);
        assert_eq!(engine.status().state, State::Recording);
        harness.take_events();

        // Capture #1 ends while recording -> enters Reconnecting.
        h1.end_with_error(ClipazError::CaptureStart("desktop locked".to_string()));
        let t_lost = t0 + Duration::from_millis(500);
        engine.tick(t_lost);
        assert!(
            matches!(&engine.status().state, State::Reconnecting(r) if r.contains("desktop locked")),
            "expected Reconnecting with reason, got {:?}",
            engine.status().state
        );
        assert_eq!(harness.start_count(), 1);
        assert_eq!(harness.take_events(), vec![Event::Changed]);

        // Just before 2 seconds: must not retry yet.
        engine.tick(t_lost + Duration::from_millis(1_999));
        assert_eq!(harness.start_count(), 1);
        assert!(matches!(engine.status().state, State::Reconnecting(_)));

        // At 2 seconds: retry #1 starts capture #2.
        let t_retry1 = t_lost + Duration::from_secs(2);
        engine.tick(t_retry1);
        h2.wait_read(1);
        assert_eq!(harness.start_count(), 2);
        assert!(matches!(engine.status().state, State::Reconnecting(_)));
        assert_eq!(engine.status().buffered_bytes, 0);

        // Retry #1 fails before producing any bytes (screen still locked).
        h2.end_with_error(ClipazError::CaptureStart("still locked".to_string()));
        engine.tick(t_retry1 + Duration::from_millis(500));
        assert!(
            matches!(&engine.status().state, State::Reconnecting(r) if r.contains("still locked")),
            "expected updated Reconnecting reason, got {:?}",
            engine.status().state
        );
        assert_eq!(harness.start_count(), 2);

        // Just before 2 seconds after retry #1: still waiting.
        engine.tick(t_retry1 + Duration::from_millis(1_999));
        assert_eq!(harness.start_count(), 2);

        // At 2 seconds after retry #1: retry #2 starts capture #3.
        let t_retry2 = t_retry1 + Duration::from_secs(2);
        engine.tick(t_retry2);
        h3.wait_read(1);
        assert_eq!(harness.start_count(), 3);
        assert!(matches!(engine.status().state, State::Reconnecting(_)));

        // Capture #3 produces bytes -> back to Recording!
        h3.push_chunk(b"unlocked-video", 2);
        harness.take_events();
        engine.tick(t_retry2 + Duration::from_millis(500));
        assert_eq!(engine.status().state, State::Recording);
        assert_eq!(engine.status().buffered_bytes, b"unlocked-video".len());
        assert_eq!(harness.take_events(), vec![Event::Changed]);

        engine.handle(Command::Quit);
    }

    #[test]
    fn capture_ending_while_recording_fails_when_reconnect_is_off() {
        let (backend, handle) = ControlledBackend::pair();
        let (harness, mut engine) = TestHarness::new(vec![StartPlan::Live(backend)], false);
        let t0 = Instant::now();

        engine.handle(Command::Start(test_settings()));
        handle.wait_read(1);
        handle.push_chunk(b"wayland-frame", 2);
        engine.tick(t0);
        assert_eq!(engine.status().state, State::Recording);
        harness.take_events();

        handle.end_with_error(ClipazError::CaptureStopped);
        engine.tick(t0 + Duration::from_millis(500));
        assert!(
            matches!(&engine.status().state, State::Failed(r) if r.contains("stopped")),
            "expected State::Failed when reconnect is off, got {:?}",
            engine.status().state
        );
        assert_eq!(engine.status().buffered_bytes, b"wayland-frame".len());
        assert_eq!(harness.take_events(), vec![Event::Changed]);

        // Buffered bytes remain saveable while Failed, and Save does not alter state.
        engine.handle(Command::Save);
        assert!(matches!(engine.status().state, State::Failed(_)));
        assert_eq!(
            engine.status().last_save,
            Some(Ok(PathBuf::from("test_clips/clip_saved.mp4")))
        );
        assert_eq!(harness.saver.calls(), vec![b"wayland-frame".to_vec()]);
        assert_eq!(harness.take_events(), vec![Event::Saved]);

        // Must never retry.
        engine.tick(t0 + Duration::from_secs(10));
        assert_eq!(harness.start_count(), 1);
        assert!(matches!(engine.status().state, State::Failed(_)));
    }

    #[test]
    fn start_error_while_reconnecting_fails() {
        let (b1, h1) = ControlledBackend::pair();
        let (harness, mut engine) = TestHarness::new(
            vec![
                StartPlan::Live(b1),
                StartPlan::Error(ClipazError::CaptureStart(
                    "ffmpeg.exe not found".to_string(),
                )),
            ],
            true,
        );
        let t0 = Instant::now();

        engine.handle(Command::Start(test_settings()));
        h1.wait_read(1);
        h1.push_chunk(b"frames", 2);
        engine.tick(t0);
        assert_eq!(engine.status().state, State::Recording);

        h1.end_with_error(ClipazError::CaptureStart("session switched".to_string()));
        let t_lost = t0 + Duration::from_millis(500);
        engine.tick(t_lost);
        assert!(matches!(engine.status().state, State::Reconnecting(_)));
        harness.take_events();

        // First retry returns Err from start_app -> transitions to Failed and stops retrying.
        engine.tick(t_lost + Duration::from_secs(2));
        assert!(
            matches!(&engine.status().state, State::Failed(r) if r.contains("ffmpeg.exe not found")),
            "expected Failed with start error, got {:?}",
            engine.status().state
        );
        assert_eq!(engine.status().buffered_bytes, 0);
        assert_eq!(harness.start_count(), 2);
        assert_eq!(harness.take_events(), vec![Event::Changed]);

        // Further ticks must not retry.
        engine.tick(t_lost + Duration::from_secs(10));
        assert_eq!(harness.start_count(), 2);
        assert!(matches!(engine.status().state, State::Failed(_)));
    }

    #[test]
    fn save_while_reconnecting_uses_old_buffer_until_retry() {
        let (b1, h1) = ControlledBackend::pair();
        let (b2, h2) = ControlledBackend::pair();
        let (harness, mut engine) =
            TestHarness::new(vec![StartPlan::Live(b1), StartPlan::Live(b2)], true);
        let t0 = Instant::now();

        engine.handle(Command::Start(test_settings()));
        h1.wait_read(1);
        h1.push_chunk(b"old-replay-bytes", 2);
        engine.tick(t0);
        assert_eq!(engine.status().state, State::Recording);

        h1.end_with_error(ClipazError::CaptureStart("uac prompt".to_string()));
        let t_lost = t0 + Duration::from_millis(500);
        engine.tick(t_lost);
        assert!(matches!(engine.status().state, State::Reconnecting(_)));
        assert_eq!(engine.status().buffered_bytes, b"old-replay-bytes".len());
        harness.take_events();

        // Save before the 2-second retry succeeds using the old buffer and keeps Reconnecting.
        engine.tick(t_lost + Duration::from_secs(1));
        engine.handle(Command::Save);
        assert!(matches!(engine.status().state, State::Reconnecting(_)));
        assert_eq!(
            engine.status().last_save,
            Some(Ok(PathBuf::from("test_clips/clip_saved.mp4")))
        );
        assert_eq!(harness.saver.calls(), vec![b"old-replay-bytes".to_vec()]);
        assert_eq!(harness.take_events(), vec![Event::Saved]);

        // At 2 seconds, the first retry replaces the old buffer.
        engine.tick(t_lost + Duration::from_secs(2));
        h2.wait_read(1);
        assert!(matches!(engine.status().state, State::Reconnecting(_)));
        assert_eq!(engine.status().buffered_bytes, 0);
        assert_eq!(harness.take_events(), vec![Event::Changed]);

        // Saving now fails because the new retry buffer is empty.
        engine.handle(Command::Save);
        assert!(matches!(engine.status().state, State::Reconnecting(_)));
        assert!(matches!(engine.status().last_save, Some(Err(_))));
        assert_eq!(harness.saver.calls().len(), 1);
        assert_eq!(harness.take_events(), vec![Event::SaveFailed]);

        engine.handle(Command::Quit);
    }

    #[test]
    fn stop_cancels_reconnecting() {
        let (b1, h1) = ControlledBackend::pair();
        let (harness, mut engine) = TestHarness::new(vec![StartPlan::Live(b1)], true);
        let t0 = Instant::now();

        engine.handle(Command::Start(test_settings()));
        h1.wait_read(1);
        h1.push_chunk(b"video", 2);
        engine.tick(t0);
        assert_eq!(engine.status().state, State::Recording);

        h1.end_with_error(ClipazError::CaptureStart("locked".to_string()));
        let t_lost = t0 + Duration::from_millis(500);
        engine.tick(t_lost);
        assert!(matches!(engine.status().state, State::Reconnecting(_)));
        harness.take_events();

        engine.handle(Command::Stop);
        assert_eq!(engine.status().state, State::Stopped);
        assert_eq!(engine.status().buffered_bytes, 0);
        assert_eq!(harness.take_events(), vec![Event::Changed]);

        // No retries after Stop.
        engine.tick(t_lost + Duration::from_secs(10));
        assert_eq!(harness.start_count(), 1);
        assert_eq!(engine.status().state, State::Stopped);
    }

    #[test]
    fn save_reports_path_and_failed_save_keeps_recording() {
        let (backend, handle) = ControlledBackend::pair();
        let (harness, mut engine) = TestHarness::new(vec![StartPlan::Live(backend)], false);
        let t0 = Instant::now();

        // Saving while Stopped sets an error in last_save and keeps Stopped.
        engine.handle(Command::Save);
        assert_eq!(engine.status().state, State::Stopped);
        assert!(matches!(engine.status().last_save, Some(Err(_))));

        engine.handle(Command::Start(test_settings()));
        handle.wait_read(1);
        handle.push_chunk(b"clip-data", 2);
        engine.tick(t0);
        assert_eq!(engine.status().state, State::Recording);

        let expected_path = PathBuf::from("test_clips/clip_20270103_201502_114.mp4");
        harness.saver.push_result(Ok(ClipMetadata {
            path: expected_path.clone(),
            bytes_written: 9,
        }));
        engine.handle(Command::Save);
        assert_eq!(engine.status().state, State::Recording);
        assert_eq!(engine.status().last_save, Some(Ok(expected_path)));

        harness.saver.push_result(Err(ClipazError::SaveFailed {
            exit_code: Some(1),
            stderr: "disk full".to_string(),
        }));
        engine.handle(Command::Save);
        assert_eq!(engine.status().state, State::Recording);
        assert!(
            matches!(&engine.status().last_save, Some(Err(msg)) if msg.contains("disk full")),
            "expected SaveFailed message in last_save, got {:?}",
            engine.status().last_save
        );

        // Capture must still be running after a failed save.
        handle.push_chunk(b"-more", 3);
        engine.tick(t0 + Duration::from_millis(500));
        assert_eq!(engine.status().state, State::Recording);
        assert_eq!(engine.status().buffered_bytes, b"clip-data-more".len());

        engine.handle(Command::Quit);
    }

    #[test]
    fn each_save_sends_one_saved_or_save_failed_event() {
        let (backend, handle) = ControlledBackend::pair();
        let (harness, mut engine) = TestHarness::new(vec![StartPlan::Live(backend)], true);
        let t0 = Instant::now();

        // Empty save while Stopped -> exactly one SaveFailed.
        engine.handle(Command::Save);
        assert_eq!(harness.take_events(), vec![Event::SaveFailed]);

        // Second identical failed save still sends one SaveFailed.
        engine.handle(Command::Save);
        assert_eq!(harness.take_events(), vec![Event::SaveFailed]);

        engine.handle(Command::Start(test_settings()));
        handle.wait_read(1);
        harness.take_events();

        // Save while Starting with empty buffer -> exactly one SaveFailed.
        engine.handle(Command::Save);
        assert_eq!(harness.take_events(), vec![Event::SaveFailed]);

        handle.push_chunk(b"payload", 2);
        engine.tick(t0);
        harness.take_events();

        // Successful save -> exactly one Saved (no Changed).
        engine.handle(Command::Save);
        assert_eq!(harness.take_events(), vec![Event::Saved]);

        // Failed saver -> exactly one SaveFailed (no Changed).
        harness.saver.push_result(Err(ClipazError::SaveFailed {
            exit_code: Some(1),
            stderr: "remux failed".to_string(),
        }));
        engine.handle(Command::Save);
        assert_eq!(harness.take_events(), vec![Event::SaveFailed]);

        engine.handle(Command::Quit);
    }

    #[test]
    fn start_replaces_running_capture() {
        let (b1, h1) = ControlledBackend::pair();
        let (b2, h2) = ControlledBackend::pair();
        let (harness, mut engine) =
            TestHarness::new(vec![StartPlan::Live(b1), StartPlan::Live(b2)], true);
        let t0 = Instant::now();

        let s1 = Settings {
            fps: 30,
            ..test_settings()
        };
        let s2 = Settings {
            fps: 60,
            ..test_settings()
        };

        engine.handle(Command::Start(s1.clone()));
        h1.wait_read(1);
        h1.push_chunk(b"old-capture", 2);
        engine.tick(t0);
        assert_eq!(engine.status().state, State::Recording);
        assert_eq!(engine.status().buffered_bytes, b"old-capture".len());
        harness.take_events();

        // Second Start stops capture #1, discards its buffer, and starts capture #2.
        engine.handle(Command::Start(s2.clone()));
        assert!(h1.is_stopped(), "previous capture must be stopped");
        h2.wait_read(1);
        assert_eq!(engine.status().state, State::Starting);
        assert_eq!(engine.status().buffered_bytes, 0);
        assert_eq!(harness.starts(), vec![s1, s2]);
        assert_eq!(harness.take_events(), vec![Event::Changed]);

        // Saving before capture #2 produces bytes fails because old buffer is gone.
        engine.handle(Command::Save);
        assert!(matches!(engine.status().last_save, Some(Err(_))));

        h2.push_chunk(b"new-capture", 2);
        engine.tick(t0 + Duration::from_millis(500));
        assert_eq!(engine.status().state, State::Recording);
        engine.handle(Command::Save);
        assert_eq!(harness.saver.calls(), vec![b"new-capture".to_vec()]);

        engine.handle(Command::Quit);
        assert!(h2.is_stopped());
    }

    #[test]
    fn quit_while_recording_stops_capture() {
        let (backend, handle) = ControlledBackend::pair();
        let (harness, mut engine) = TestHarness::new(vec![StartPlan::Live(backend)], true);
        let t0 = Instant::now();

        engine.handle(Command::Start(test_settings()));
        handle.wait_read(1);
        handle.push_chunk(b"recording", 2);
        engine.tick(t0);
        assert_eq!(engine.status().state, State::Recording);
        assert!(!engine.is_quit());
        harness.take_events();

        engine.handle(Command::Quit);
        assert!(engine.is_quit());
        assert!(handle.is_stopped());
        assert_eq!(engine.status().state, State::Stopped);
        assert_eq!(engine.status().buffered_bytes, 0);
        assert_eq!(harness.take_events(), vec![Event::Changed]);
    }

    #[test]
    fn quit_while_reconnecting_stops_retrying() {
        let (b1, h1) = ControlledBackend::pair();
        let (harness, mut engine) = TestHarness::new(vec![StartPlan::Live(b1)], true);
        let t0 = Instant::now();

        engine.handle(Command::Start(test_settings()));
        h1.wait_read(1);
        h1.push_chunk(b"frames", 2);
        engine.tick(t0);
        assert_eq!(engine.status().state, State::Recording);

        h1.end_with_error(ClipazError::CaptureStart("lost screen".to_string()));
        let t_lost = t0 + Duration::from_millis(500);
        engine.tick(t_lost);
        assert!(matches!(engine.status().state, State::Reconnecting(_)));
        harness.take_events();

        engine.handle(Command::Quit);
        assert!(engine.is_quit());
        assert_eq!(engine.status().state, State::Stopped);
        assert_eq!(engine.status().buffered_bytes, 0);
        assert_eq!(harness.take_events(), vec![Event::Changed]);

        // Ticking well past the reconnect interval must not retry.
        engine.tick(t_lost + Duration::from_secs(10));
        assert_eq!(harness.start_count(), 1);
        assert_eq!(engine.status().state, State::Stopped);
    }

    #[test]
    fn start_publishes_starting_state_before_start_app_returns() {
        let observed_during_start: Arc<Mutex<Option<State>>> = Arc::new(Mutex::new(None));
        let observed_cb = Arc::clone(&observed_during_start);
        let shared_slot: Arc<Mutex<Option<Arc<Mutex<Status>>>>> = Arc::new(Mutex::new(None));
        let shared_slot_cb = Arc::clone(&shared_slot);

        let mut engine = Engine::new(
            move |_settings: &Settings| -> Result<App<SharedSaver>, ClipazError> {
                let status = shared_slot_cb
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .lock()
                    .unwrap()
                    .clone();
                *observed_cb.lock().unwrap() = Some(status.state);
                Err(ClipazError::CaptureStart("cancelled".to_string()))
            },
            |_ev| {},
            false,
        );
        *shared_slot.lock().unwrap() = Some(engine.shared_status());

        engine.handle(Command::Start(test_settings()));

        assert_eq!(
            *observed_during_start.lock().unwrap(),
            Some(State::Starting),
            "shared_status must already report State::Starting while start_app blocks"
        );
        assert!(matches!(engine.status().state, State::Failed(_)));
    }

    #[test]
    fn non_monotonic_tick_does_not_panic_or_retry_early() {
        let (b1, h1) = ControlledBackend::pair();
        let (harness, mut engine) = TestHarness::new(vec![StartPlan::Live(b1)], true);
        let t_later = Instant::now();

        engine.handle(Command::Start(test_settings()));
        h1.wait_read(1);
        h1.push_chunk(b"data", 2);
        engine.tick(t_later);
        assert_eq!(engine.status().state, State::Recording);

        h1.end_with_error(ClipazError::CaptureStart("interrupted".to_string()));
        let t_lost = t_later + Duration::from_secs(5);
        engine.tick(t_lost);
        assert!(matches!(engine.status().state, State::Reconnecting(_)));

        // Calling tick with an earlier timestamp must not underflow or retry early.
        engine.tick(t_later);
        assert_eq!(harness.start_count(), 1);
        assert!(matches!(engine.status().state, State::Reconnecting(_)));

        engine.handle(Command::Quit);
    }

    #[test]
    fn engine_handle_quit_finishes_in_progress_save_before_stopping_capture() {
        struct BlockingSaver {
            entered_tx: Mutex<Option<mpsc::Sender<()>>>,
            release_rx: Mutex<mpsc::Receiver<()>>,
        }

        impl ClipSaver for BlockingSaver {
            fn save(
                &self,
                mpegts_bytes: &[u8],
                output_dir: &Path,
            ) -> Result<ClipMetadata, ClipazError> {
                if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let _ = self.release_rx.lock().unwrap().recv();
                Ok(ClipMetadata {
                    path: output_dir.join("clip_finished.mp4"),
                    bytes_written: mpegts_bytes.len() as u64,
                })
            }
        }

        let (backend, backend_handle) = ControlledBackend::pair();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (saved_tx, saved_rx) = mpsc::channel();

        let mut backend_opt = Some(backend);
        let mut saver_opt = Some(BlockingSaver {
            entered_tx: Mutex::new(Some(entered_tx)),
            release_rx: Mutex::new(release_rx),
        });

        let mut engine_handle = EngineHandle::spawn(
            move |settings: &Settings| {
                let backend = backend_opt
                    .take()
                    .ok_or_else(|| ClipazError::CaptureStart("already started".to_string()))?;
                let saver = saver_opt
                    .take()
                    .ok_or_else(|| ClipazError::CaptureStart("no saver".to_string()))?;
                App::start(settings.to_config(), backend, saver)
            },
            move |ev| {
                if ev == Event::Saved {
                    let _ = saved_tx.send(());
                }
            },
            false,
        )
        .expect("engine thread should spawn");

        assert!(engine_handle.send(Command::Start(test_settings())));
        backend_handle.wait_read(1);
        backend_handle.push_chunk(b"important-clip", 2);

        // Start a save and wait until the engine thread is blocked inside save().
        assert!(engine_handle.send(Command::Save));
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("engine thread should begin save");

        // Queue Quit while save is still in progress: capture must not be stopped yet.
        assert!(engine_handle.send(Command::Quit));
        assert!(!backend_handle.is_stopped());

        // Let the save finish; Quit should then stop capture and exit cleanly.
        release_tx.send(()).unwrap();
        saved_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("in-progress save should complete before Quit stops the engine");
        engine_handle.shutdown();

        assert!(backend_handle.is_stopped());
        let final_status = engine_handle.status();
        assert_eq!(final_status.state, State::Stopped);
        assert_eq!(
            final_status.last_save,
            Some(Ok(PathBuf::from("test_clips/clip_finished.mp4")))
        );
    }

    #[test]
    fn starting_capture_delivering_bytes_then_dying_before_tick_reconnects() {
        let (b1, h1) = ControlledBackend::pair();
        let (b2, h2) = ControlledBackend::pair();
        let (harness, mut engine) =
            TestHarness::new(vec![StartPlan::Live(b1), StartPlan::Live(b2)], true);
        let t0 = Instant::now();

        engine.handle(Command::Start(test_settings()));
        h1.wait_read(1);
        // Deliver bytes and fail before any tick observes Recording.
        h1.push_chunk(b"brief-bytes", 2);
        h1.end_with_error(ClipazError::CaptureStart("screen flickered".to_string()));
        harness.take_events();

        engine.tick(t0);
        assert!(
            matches!(&engine.status().state, State::Reconnecting(r) if r.contains("screen flickered")),
            "expected Reconnecting when bytes arrived before death, got {:?}",
            engine.status().state
        );
        assert_eq!(engine.status().buffered_bytes, b"brief-bytes".len());
        assert_eq!(harness.take_events(), vec![Event::Changed]);

        // Preserved bytes can still be saved before the first retry.
        engine.handle(Command::Save);
        assert_eq!(harness.saver.calls(), vec![b"brief-bytes".to_vec()]);
        assert_eq!(harness.take_events(), vec![Event::Saved]);

        // Next retry happens at exactly 2 seconds, not before.
        engine.tick(t0 + Duration::from_millis(1_999));
        assert_eq!(harness.start_count(), 1);
        engine.tick(t0 + Duration::from_secs(2));
        h2.wait_read(1);
        assert_eq!(harness.start_count(), 2);
        assert_eq!(engine.status().buffered_bytes, 0);

        engine.handle(Command::Quit);
    }

    #[test]
    fn reconnecting_retry_delivering_bytes_then_dying_before_tick_preserves_buffer() {
        let (b1, h1) = ControlledBackend::pair();
        let (b2, h2) = ControlledBackend::pair();
        let (b3, h3) = ControlledBackend::pair();
        let (harness, mut engine) = TestHarness::new(
            vec![
                StartPlan::Live(b1),
                StartPlan::Live(b2),
                StartPlan::Live(b3),
            ],
            true,
        );
        let t0 = Instant::now();

        engine.handle(Command::Start(test_settings()));
        h1.wait_read(1);
        h1.push_chunk(b"initial", 2);
        engine.tick(t0);
        assert_eq!(engine.status().state, State::Recording);

        h1.end_with_error(ClipazError::CaptureStart("lost-1".to_string()));
        let t_lost = t0 + Duration::from_millis(500);
        engine.tick(t_lost);
        assert!(matches!(engine.status().state, State::Reconnecting(_)));

        // Retry #1 starts at +2s, delivers bytes, and dies before the next tick.
        let t_retry1 = t_lost + Duration::from_secs(2);
        engine.tick(t_retry1);
        h2.wait_read(1);
        h2.push_chunk(b"retry-bytes", 2);
        h2.end_with_error(ClipazError::CaptureStart("lost-2".to_string()));
        harness.take_events();

        let t_retry1_died = t_retry1 + Duration::from_millis(500);
        engine.tick(t_retry1_died);
        assert!(
            matches!(&engine.status().state, State::Reconnecting(r) if r.contains("lost-2")),
            "dead retry must stay Reconnecting (not Recording), got {:?}",
            engine.status().state
        );
        assert_eq!(engine.status().buffered_bytes, b"retry-bytes".len());
        assert_eq!(harness.take_events(), vec![Event::Changed]);

        // Retry's buffer remains saveable until retry #2 replaces it 2 seconds later.
        engine.handle(Command::Save);
        assert_eq!(harness.saver.calls(), vec![b"retry-bytes".to_vec()]);
        assert_eq!(harness.take_events(), vec![Event::Saved]);

        engine.tick(t_retry1_died + Duration::from_millis(1_999));
        assert_eq!(harness.start_count(), 2);
        engine.tick(t_retry1_died + Duration::from_secs(2));
        h3.wait_read(1);
        assert_eq!(harness.start_count(), 3);
        assert_eq!(engine.status().buffered_bytes, 0);

        engine.handle(Command::Quit);
    }

    #[test]
    fn engine_handle_ticks_periodically_to_enter_recording() {
        let (backend, backend_handle) = ControlledBackend::pair();
        let mut backend_opt = Some(backend);
        let saver = TestSaver::new();
        let (changed_tx, changed_rx) = mpsc::channel();

        let mut engine_handle = EngineHandle::spawn(
            move |settings: &Settings| {
                let backend = backend_opt
                    .take()
                    .ok_or_else(|| ClipazError::CaptureStart("already started".to_string()))?;
                App::start(
                    settings.to_config(),
                    backend,
                    SharedSaver(Arc::clone(&saver)),
                )
            },
            move |ev| {
                if ev == Event::Changed {
                    let _ = changed_tx.send(());
                }
            },
            false,
        )
        .expect("engine thread should spawn");

        assert!(engine_handle.send(Command::Start(test_settings())));
        backend_handle.wait_read(1);
        backend_handle.push_chunk(b"live-stream", 2);

        // Wait via the Event::Changed channel until a periodic tick observes bytes
        // and transitions Starting -> Recording (no thread::sleep).
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let status = engine_handle.status();
            if status.state == State::Recording {
                assert_eq!(status.buffered_bytes, b"live-stream".len());
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            changed_rx
                .recv_timeout(remaining)
                .expect("periodic engine tick should transition Starting -> Recording");
        }

        engine_handle.shutdown();
        assert!(backend_handle.is_stopped());
    }

    #[test]
    fn engine_loop_ticks_after_command_when_interval_elapsed() {
        let (backend, backend_handle) = ControlledBackend::pair();
        let mut backend_opt = Some(backend);
        let saver = TestSaver::new();

        let t0 = Instant::now();
        let clock = Arc::new(Mutex::new(t0));
        let clock_in_start = Arc::clone(&clock);
        let clock_in_loop = Arc::clone(&clock);

        let recorded_states: Arc<Mutex<Vec<State>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded_states_cb = Arc::clone(&recorded_states);
        let shared_slot: Arc<Mutex<Option<Arc<Mutex<Status>>>>> = Arc::new(Mutex::new(None));
        let shared_slot_cb = Arc::clone(&shared_slot);

        let engine = Engine::new(
            move |settings: &Settings| {
                let backend = backend_opt
                    .take()
                    .ok_or_else(|| ClipazError::CaptureStart("already started".to_string()))?;
                let app = App::start(
                    settings.to_config(),
                    backend,
                    SharedSaver(Arc::clone(&saver)),
                )?;
                // Push bytes while handling Start, and advance the injected clock past
                // TICK_INTERVAL so the post-command tick branch must run immediately.
                backend_handle.wait_read(1);
                backend_handle.push_chunk(b"after-cmd", 2);
                *clock_in_start.lock().unwrap() = t0 + TICK_INTERVAL;
                Ok(app)
            },
            move |_ev| {
                if let Some(shared) = shared_slot_cb.lock().unwrap().as_ref() {
                    let state = shared.lock().unwrap().state.clone();
                    recorded_states_cb.lock().unwrap().push(state);
                }
            },
            false,
        );
        *shared_slot.lock().unwrap() = Some(engine.shared_status());

        // Pre-queue both commands so recv_timeout returns Ok(_) on every iteration
        // and never hits Timeout; Recording can only be reached via the post-command tick.
        let (tx, rx) = mpsc::channel();
        tx.send(Command::Start(test_settings())).unwrap();
        tx.send(Command::Quit).unwrap();

        let quit_requested = AtomicBool::new(false);
        run_engine_loop_with(
            engine,
            rx,
            TICK_INTERVAL,
            move || *clock_in_loop.lock().unwrap(),
            &quit_requested,
        );

        let states = recorded_states.lock().unwrap();
        assert!(
            states.contains(&State::Recording),
            "expected post-command tick to reach State::Recording, saw {states:?}"
        );
    }

    #[test]
    fn shutdown_with_starting_timeout_gives_up_when_stuck_in_starting() {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();

        let mut engine_handle = EngineHandle::spawn(
            move |_settings: &Settings| -> Result<App<SharedSaver>, ClipazError> {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                Err(ClipazError::CaptureStart("canceled".to_string()))
            },
            |_ev| {},
            false,
        )
        .expect("engine thread should spawn");

        assert!(engine_handle.send(Command::Start(test_settings())));
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("start_app should be entered");
        assert_eq!(engine_handle.status().state, State::Starting);

        let exited_cleanly =
            engine_handle.shutdown_with_starting_timeout(Duration::from_millis(60));
        assert!(
            !exited_cleanly,
            "shutdown must give up when engine remains stuck in Starting"
        );
        assert!(
            !engine_handle.shutdown_with_starting_timeout(Duration::from_millis(10)),
            "repeated shutdown call while still stuck must still return false"
        );

        // Dropping the handle after giving up must not block on the detached thread.
        drop(engine_handle);
        let _ = release_tx.send(());
    }

    #[test]
    fn shutdown_with_starting_timeout_waits_for_in_progress_save_past_starting_timeout() {
        struct GateSaver {
            entered_tx: Mutex<Option<mpsc::Sender<()>>>,
            release_rx: Mutex<mpsc::Receiver<()>>,
            completed: AtomicBool,
        }

        struct ArcGateSaver(Arc<GateSaver>);

        impl ClipSaver for ArcGateSaver {
            fn save(
                &self,
                mpegts_bytes: &[u8],
                output_dir: &Path,
            ) -> Result<ClipMetadata, ClipazError> {
                if let Some(tx) = self.0.entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let _ = self.0.release_rx.lock().unwrap().recv();
                self.0.completed.store(true, Ordering::Release);
                Ok(ClipMetadata {
                    path: output_dir.join("clip_gated.mp4"),
                    bytes_written: mpegts_bytes.len() as u64,
                })
            }
        }

        let (backend, backend_handle) = ControlledBackend::pair();
        let mut backend_opt = Some(backend);
        let (save_entered_tx, save_entered_rx) = mpsc::channel();
        let (save_release_tx, save_release_rx) = mpsc::channel();
        let saver = Arc::new(GateSaver {
            entered_tx: Mutex::new(Some(save_entered_tx)),
            release_rx: Mutex::new(save_release_rx),
            completed: AtomicBool::new(false),
        });
        let saver_for_start = Arc::clone(&saver);
        let (changed_tx, changed_rx) = mpsc::channel();

        let mut engine_handle = EngineHandle::spawn(
            move |settings: &Settings| {
                let backend = backend_opt
                    .take()
                    .ok_or_else(|| ClipazError::CaptureStart("already started".to_string()))?;
                App::start(
                    settings.to_config(),
                    backend,
                    ArcGateSaver(Arc::clone(&saver_for_start)),
                )
            },
            move |ev| {
                if ev == Event::Changed {
                    let _ = changed_tx.send(());
                }
            },
            false,
        )
        .expect("engine thread should spawn");

        assert!(engine_handle.send(Command::Start(test_settings())));
        backend_handle.wait_read(1);
        backend_handle.push_chunk(b"buffered-video", 2);

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if engine_handle.status().state == State::Recording {
                break;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            changed_rx
                .recv_timeout(remaining)
                .expect("engine should reach Recording");
        }

        assert!(engine_handle.send(Command::Save));
        save_entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("save should be in progress");

        let (shutdown_done_tx, shutdown_done_rx) = mpsc::channel();
        let shutdown_thread = thread::spawn(move || {
            let exited_cleanly =
                engine_handle.shutdown_with_starting_timeout(Duration::from_millis(10));
            let _ = shutdown_done_tx.send(exited_cleanly);
        });

        // Must NOT give up after the 10ms starting timeout while a save is running.
        assert!(
            matches!(
                shutdown_done_rx.recv_timeout(Duration::from_millis(80)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ),
            "shutdown must keep waiting for an in-progress save"
        );

        save_release_tx.send(()).unwrap();
        let exited_cleanly = shutdown_done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("shutdown should finish once the save completes");
        shutdown_thread.join().unwrap();

        assert!(exited_cleanly);
        assert!(saver.completed.load(Ordering::Acquire));
        assert!(backend_handle.is_stopped());
    }

    #[test]
    fn shutdown_skips_queued_start_behind_blocked_start() {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let start_calls = Arc::new(AtomicUsize::new(0));
        let start_calls_cb = Arc::clone(&start_calls);

        let mut engine_handle = EngineHandle::spawn(
            move |_settings: &Settings| -> Result<App<SharedSaver>, ClipazError> {
                let call = start_calls_cb.fetch_add(1, Ordering::AcqRel) + 1;
                if call == 1 {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                }
                Err(ClipazError::CaptureStart("canceled".to_string()))
            },
            |_ev| {},
            false,
        )
        .expect("engine thread should spawn");

        // First Start blocks (e.g. open Linux screen picker).
        assert!(engine_handle.send(Command::Start(test_settings())));
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first start_app should be entered");

        // User clicks Apply (queueing a second Start), then closes the window while
        // the first Start is still blocked.
        let mut updated = test_settings();
        updated.fps = 30;
        assert!(engine_handle.send(Command::Start(updated)));

        let finished = Arc::clone(&engine_handle.finished);
        assert!(
            !engine_handle.shutdown_with_starting_timeout(Duration::from_millis(40)),
            "shutdown should arm quit_requested and queue Quit before timing out"
        );

        // Now release the first blocked start_app and wait for the engine thread to exit.
        release_tx.send(()).unwrap();
        let (lock, cvar) = &*finished;
        let (done, _) = cvar
            .wait_timeout_while(lock.lock().unwrap(), Duration::from_secs(2), |done| !*done)
            .unwrap();
        assert!(
            *done,
            "engine thread should exit once first start_app unblocks"
        );

        assert_eq!(
            start_calls.load(Ordering::Acquire),
            1,
            "queued Start must be skipped once shutdown has been requested"
        );
    }

    #[test]
    fn queued_start_is_superseded_by_newer_start_or_stop() {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let seen_fps = Arc::new(Mutex::new(Vec::new()));
        let seen_fps_cb = Arc::clone(&seen_fps);
        let (third_done_tx, third_done_rx) = mpsc::channel();

        let mut engine_handle = EngineHandle::spawn(
            move |settings: &Settings| -> Result<App<SharedSaver>, ClipazError> {
                seen_fps_cb.lock().unwrap().push(settings.fps);
                if settings.fps == 60 {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                } else if settings.fps == 120 {
                    let _ = third_done_tx.send(());
                }
                Err(ClipazError::CaptureStart("stub".to_string()))
            },
            |_ev| {},
            false,
        )
        .expect("engine thread should spawn");

        let mut s1 = test_settings();
        s1.fps = 60;
        let mut s2 = test_settings();
        s2.fps = 30;
        let mut s3 = test_settings();
        s3.fps = 120;

        assert!(engine_handle.send(Command::Start(s1)));
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first Start should be entered");

        // Queue stale s2 followed by newer s3 while s1 is still blocked.
        assert!(engine_handle.send(Command::Start(s2)));
        assert!(engine_handle.send(Command::Start(s3)));
        release_tx.send(()).unwrap();

        third_done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("latest Start should execute");
        engine_handle.shutdown();

        assert_eq!(
            *seen_fps.lock().unwrap(),
            vec![60, 120],
            "stale queued Start(30) should be skipped in favor of newer Start(120)"
        );
    }

    #[test]
    fn start_is_superseded_handles_stop_save_quit_and_empty_queue() {
        let not_quitting = AtomicBool::new(false);
        let quitting = AtomicBool::new(true);

        // Empty queue is not superseded unless quit_requested is armed.
        assert!(!start_is_superseded(&VecDeque::new(), &not_quitting));
        assert!(start_is_superseded(&VecDeque::new(), &quitting));

        // A queued Stop or newer Start supersedes the pending Start.
        assert!(start_is_superseded(
            &VecDeque::from([Command::Stop]),
            &not_quitting
        ));
        assert!(start_is_superseded(
            &VecDeque::from([Command::Start(test_settings())]),
            &not_quitting
        ));

        // A queued Save stops the scan so a Start ahead of a Save is not skipped
        // by a later Start/Stop unless quit_requested is set.
        assert!(!start_is_superseded(
            &VecDeque::from([Command::Save, Command::Start(test_settings())]),
            &not_quitting
        ));
        assert!(!start_is_superseded(
            &VecDeque::from([Command::Save, Command::Stop]),
            &not_quitting
        ));
        assert!(start_is_superseded(
            &VecDeque::from([Command::Save, Command::Start(test_settings())]),
            &quitting
        ));

        // A queued Quit alone without quit_requested preserves direct loop-test semantics.
        assert!(!start_is_superseded(
            &VecDeque::from([Command::Quit]),
            &not_quitting
        ));
        assert!(start_is_superseded(
            &VecDeque::from([Command::Quit]),
            &quitting
        ));
    }
}
