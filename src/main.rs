use std::ffi::OsString;
#[cfg(target_os = "linux")]
use std::io::IsTerminal;
use std::io::{self, BufRead, Write};
use std::process::ExitCode;
#[cfg(any(test, target_os = "linux"))]
use std::sync::mpsc;
#[cfg(target_os = "linux")]
use std::thread;

use clipaz::app::App;
#[cfg(target_os = "linux")]
use clipaz::capture::linux::LinuxCapture;
use clipaz::capture::test_pattern::TestPatternCapture;
#[cfg(target_os = "windows")]
use clipaz::capture::windows::WindowsCapture;
use clipaz::cli::{CliOptions, parse_args, usage};
use clipaz::error::ClipazError;
use clipaz::saver::{ClipSaver, FfmpegSaver};

#[derive(Debug)]
enum ControlEvent {
    Save,
    Status,
    Unknown(String),
    Quit,
    InputError(io::Error),
}

enum LoopAction {
    Continue,
    Stop { ok: bool },
}

fn parse_interactive_line(line: &str) -> ControlEvent {
    let cmd = line.trim();
    if cmd.eq_ignore_ascii_case("s") || cmd.eq_ignore_ascii_case("save") {
        ControlEvent::Save
    } else if cmd.eq_ignore_ascii_case("q") || cmd.eq_ignore_ascii_case("quit") {
        ControlEvent::Quit
    } else if cmd.is_empty() {
        ControlEvent::Status
    } else {
        ControlEvent::Unknown(cmd.to_string())
    }
}

fn handle_control_event<W: Write, E: Write, S: ClipSaver>(
    app: &App<S>,
    event: ControlEvent,
    out: &mut W,
    err: &mut E,
) -> LoopAction {
    match event {
        ControlEvent::Quit => return LoopAction::Stop { ok: true },
        ControlEvent::InputError(io_err) => {
            let _ = writeln!(err, "Input error: {io_err}");
            return LoopAction::Stop { ok: false };
        }
        ControlEvent::Save | ControlEvent::Status | ControlEvent::Unknown(_)
            if app.last_error().is_some() =>
        {
            return LoopAction::Stop { ok: true };
        }
        ControlEvent::Save => match app.save_clip() {
            Ok(meta) => {
                let _ = writeln!(
                    out,
                    "Saved clip: {} ({} bytes)",
                    meta.path.display(),
                    meta.bytes_written
                );
            }
            Err(ClipazError::EmptyBuffer) => {
                let _ = writeln!(err, "Buffer is empty; wait a moment before saving.");
            }
            Err(save_err) => {
                let _ = writeln!(err, "Save failed: {save_err}");
            }
        },
        ControlEvent::Status => {
            let stats = app.stats();
            let _ = writeln!(
                out,
                "Buffered: {} bytes ({} chunks)",
                stats.total_bytes, stats.chunk_count
            );
        }
        ControlEvent::Unknown(cmd) => {
            let _ = writeln!(
                out,
                "Unknown command '{cmd}'. Type 's' to save or 'q' to quit."
            );
        }
    }

    if app.last_error().is_some() {
        return LoopAction::Stop { ok: true };
    }

    LoopAction::Continue
}

fn finalize_app<E: Write, S>(app: &mut App<S>, loop_ok: bool, err: &mut E) -> bool {
    app.shutdown();
    if !loop_ok {
        return false;
    }
    if let Some(capture_err) = app.last_error() {
        let _ = writeln!(err, "Capture error: {capture_err}");
        return false;
    }
    true
}

#[cfg(target_os = "linux")]
fn map_signal(sig: i32) -> Option<ControlEvent> {
    match sig {
        signal_hook::consts::SIGUSR1 => Some(ControlEvent::Save),
        signal_hook::consts::SIGINT | signal_hook::consts::SIGTERM => Some(ControlEvent::Quit),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
struct SignalWatcher {
    handle: signal_hook::iterator::Handle,
    thread: Option<thread::JoinHandle<()>>,
}

#[cfg(target_os = "linux")]
impl SignalWatcher {
    fn spawn(signals: &[i32], tx: mpsc::Sender<ControlEvent>) -> Result<Self, ClipazError> {
        let mut signal_iter = signal_hook::iterator::Signals::new(signals)?;
        let handle = signal_iter.handle();
        let thread = thread::Builder::new()
            .name("clipaz-signals".to_string())
            .spawn(move || {
                for sig in signal_iter.forever() {
                    if let Some(event) = map_signal(sig) {
                        let is_quit = matches!(event, ControlEvent::Quit);
                        if tx.send(event).is_err() || is_quit {
                            break;
                        }
                    }
                }
            })?;
        Ok(Self {
            handle,
            thread: Some(thread),
        })
    }

    fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.handle.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for SignalWatcher {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StdinMode {
    /// Foreground TTY: read interactive commands and quit on EOF (`Ctrl+D`).
    Interactive,
    /// Background TTY (`clipaz &`): skip reading stdin to avoid `SIGTTIN` job suspension.
    Background,
    /// Piped or redirected stdin (e.g. `</dev/null`, systemd, shortcut): read piped
    /// commands, but keep running on EOF so `SIGUSR1` / `SIGTERM` remain active.
    Headless,
}

#[cfg(target_os = "linux")]
fn stdin_mode_from(is_terminal: bool, is_foreground_pgrp: bool) -> StdinMode {
    if !is_terminal {
        StdinMode::Headless
    } else if is_foreground_pgrp {
        StdinMode::Interactive
    } else {
        StdinMode::Background
    }
}

#[cfg(target_os = "linux")]
fn detect_stdin_mode() -> StdinMode {
    let is_terminal = io::stdin().is_terminal();
    let is_foreground = if is_terminal {
        // SAFETY: `tcgetpgrp` and `getpgrp` are simple POSIX queries with no pointer args.
        let fg_pgrp = unsafe { libc::tcgetpgrp(libc::STDIN_FILENO) };
        let own_pgrp = unsafe { libc::getpgrp() };
        fg_pgrp >= 0 && fg_pgrp == own_pgrp
    } else {
        false
    };
    stdin_mode_from(is_terminal, is_foreground)
}

#[cfg(target_os = "linux")]
fn spawn_stdin_reader(
    tx: mpsc::Sender<ControlEvent>,
    quit_on_eof: bool,
) -> Result<(), ClipazError> {
    thread::Builder::new()
        .name("clipaz-stdin".to_string())
        .spawn(move || {
            let stdin = io::stdin();
            let mut reader = stdin.lock();
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => {
                        if quit_on_eof {
                            let _ = tx.send(ControlEvent::Quit);
                        }
                        break;
                    }
                    Ok(_) => {
                        let event = parse_interactive_line(&line);
                        let is_quit = matches!(event, ControlEvent::Quit);
                        if tx.send(event).is_err() || is_quit {
                            break;
                        }
                    }
                    Err(io_err) => {
                        let _ = tx.send(ControlEvent::InputError(io_err));
                        break;
                    }
                }
            }
        })?;
    Ok(())
}

#[cfg(any(test, target_os = "linux"))]
fn run_control_loop<W: Write, E: Write, S: ClipSaver>(
    app: &mut App<S>,
    rx: &mpsc::Receiver<ControlEvent>,
    out: &mut W,
    err: &mut E,
) -> bool {
    let mut loop_ok = true;
    while let Ok(event) = rx.recv() {
        if let LoopAction::Stop { ok } = handle_control_event(app, event, out, err) {
            loop_ok = ok;
            break;
        }
    }
    finalize_app(app, loop_ok, err)
}

fn parse_os_args(args: impl IntoIterator<Item = OsString>) -> Result<CliOptions, ClipazError> {
    let utf8_args: Vec<String> = args
        .into_iter()
        .map(|arg| {
            arg.into_string().map_err(|raw| {
                ClipazError::InvalidConfig(format!(
                    "argument is not valid UTF-8: {}",
                    raw.to_string_lossy()
                ))
            })
        })
        .collect::<Result<_, _>>()?;
    parse_args(utf8_args)
}

#[cfg(any(test, not(target_os = "linux")))]
fn run_interactive_loop<R: BufRead, W: Write, E: Write, S: ClipSaver>(
    app: &mut App<S>,
    mut reader: R,
    out: &mut W,
    err: &mut E,
) -> bool {
    let mut line = String::new();
    let mut loop_ok = true;
    loop {
        line.clear();
        let event = match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => parse_interactive_line(&line),
            Err(io_err) => ControlEvent::InputError(io_err),
        };
        if let LoopAction::Stop { ok } = handle_control_event(app, event, out, err) {
            loop_ok = ok;
            break;
        }
    }

    finalize_app(app, loop_ok, err)
}

fn start_app(options: CliOptions) -> Result<(App<FfmpegSaver>, &'static str), ClipazError> {
    if options.test_pattern {
        let backend = TestPatternCapture::start(&options.config)?;
        let app = App::start(options.config, backend, FfmpegSaver::new())?;
        return Ok((app, "test-pattern"));
    }

    #[cfg(target_os = "linux")]
    {
        let backend = LinuxCapture::start(&options.config)?;
        let app = App::start(options.config, backend, FfmpegSaver::new())?;
        Ok((app, "linux-wayland"))
    }

    #[cfg(target_os = "windows")]
    {
        let backend = WindowsCapture::start(&options.config, 0)?;
        let app = App::start(options.config, backend, FfmpegSaver::new())?;
        Ok((app, "windows-ddagrab"))
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        Err(ClipazError::CaptureStart(
            "live desktop capture is currently only supported on Linux and Windows; run with --test-pattern"
                .to_string(),
        ))
    }
}

fn main() -> ExitCode {
    let options = match parse_os_args(std::env::args_os().skip(1)) {
        Ok(opts) => opts,
        Err(err) => {
            eprintln!("Error: {err}\n\n{}", usage());
            return ExitCode::FAILURE;
        }
    };

    let banner_cfg = options.config.clone();
    let (mut app, mode) = match start_app(options) {
        Ok(started) => started,
        Err(err) => {
            eprintln!("Error: {err}");
            return ExitCode::FAILURE;
        }
    };

    println!(
        "clipaz recording ({mode}): {}s buffer, {} MiB cap, {} fps, {} kbps -> {}",
        banner_cfg.buffer_duration.as_secs(),
        banner_cfg.max_buffer_bytes / (1024 * 1024),
        banner_cfg.fps,
        banner_cfg.bitrate_kbps,
        banner_cfg.output_dir.display()
    );

    let mut stdout = io::stdout();
    let mut stderr = io::stderr();

    #[cfg(target_os = "linux")]
    let ok = {
        use signal_hook::consts::{SIGINT, SIGTERM, SIGUSR1};

        // Registered after `start_app` so `Ctrl+C` still aborts a blocking KDE
        // ScreenCast portal dialog cleanly before capture begins.
        let (tx, rx) = mpsc::channel();
        let watcher = match SignalWatcher::spawn(&[SIGUSR1, SIGINT, SIGTERM], tx.clone()) {
            Ok(watcher) => watcher,
            Err(err) => {
                eprintln!("Error: failed to register signal handlers: {err}");
                app.shutdown();
                return ExitCode::FAILURE;
            }
        };

        let stdin_mode = detect_stdin_mode();
        if stdin_mode != StdinMode::Background
            && let Err(err) = spawn_stdin_reader(tx, stdin_mode == StdinMode::Interactive)
        {
            eprintln!("Error: failed to start input reader: {err}");
            watcher.stop();
            app.shutdown();
            return ExitCode::FAILURE;
        }

        println!(
            "Controls: [s] save clip, [Enter] status, [q] or Ctrl+C quit, SIGUSR1 (pkill -USR1 clipaz) save"
        );
        let ok = run_control_loop(&mut app, &rx, &mut stdout, &mut stderr);
        watcher.stop();
        ok
    };

    #[cfg(not(target_os = "linux"))]
    let ok = {
        println!("Controls: [s] save clip, [Enter] status, [q] or Ctrl+C quit");
        let stdin = io::stdin();
        run_interactive_loop(&mut app, stdin.lock(), &mut stdout, &mut stderr)
    };

    if ok {
        println!("clipaz stopped.");
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::Duration;

    use clipaz::app::App;
    use clipaz::capture::CaptureBackend;
    use clipaz::capture::fake::{FakeCaptureBackend, FakeCaptureEvent};
    use clipaz::config::Config;
    use clipaz::error::ClipazError;
    use clipaz::saver::{ClipMetadata, ClipSaver};

    use super::run_interactive_loop;

    struct NotifyingBackend {
        inner: FakeCaptureBackend,
        done_tx: Option<mpsc::Sender<()>>,
    }

    impl NotifyingBackend {
        fn new(
            events: impl IntoIterator<Item = FakeCaptureEvent>,
            stopped: Arc<AtomicBool>,
        ) -> (Self, mpsc::Receiver<()>) {
            let (done_tx, done_rx) = mpsc::channel();
            (
                Self {
                    inner: FakeCaptureBackend::new(events, stopped),
                    done_tx: Some(done_tx),
                },
                done_rx,
            )
        }
    }

    impl CaptureBackend for NotifyingBackend {
        fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, ClipazError> {
            self.inner.read_chunk(buf)
        }

        fn stop(&mut self) {
            self.inner.stop();
            if let Some(tx) = self.done_tx.take() {
                let _ = tx.send(());
            }
        }
    }

    struct StubSaver {
        saved_count: Mutex<usize>,
    }

    impl StubSaver {
        fn new() -> Self {
            Self {
                saved_count: Mutex::new(0),
            }
        }

        fn saved_count(&self) -> usize {
            *self.saved_count.lock().unwrap()
        }
    }

    struct SharedSaver(Arc<StubSaver>);

    impl ClipSaver for SharedSaver {
        fn save(
            &self,
            mpegts_bytes: &[u8],
            output_dir: &Path,
        ) -> Result<ClipMetadata, ClipazError> {
            *self.0.saved_count.lock().unwrap() += 1;
            Ok(ClipMetadata {
                path: output_dir.join("clip_test.mp4"),
                bytes_written: mpegts_bytes.len() as u64,
            })
        }
    }

    #[test]
    fn interactive_loop_handles_save_and_quit_commands() {
        let stopped = Arc::new(AtomicBool::new(false));
        let (backend, done_rx) = NotifyingBackend::new(
            [FakeCaptureEvent::Chunk(b"mpegts-frame".to_vec())],
            Arc::clone(&stopped),
        );
        let saver = Arc::new(StubSaver::new());
        let mut app =
            App::start(Config::default(), backend, SharedSaver(Arc::clone(&saver))).unwrap();

        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader should ingest scripted chunk");

        let mut out = Vec::new();
        let mut err = Vec::new();
        let ok = run_interactive_loop(&mut app, Cursor::new("s\nq\n"), &mut out, &mut err);

        assert!(ok, "expected clean interactive exit");
        assert_eq!(saver.saved_count(), 1);
        let stdout_text = String::from_utf8(out).unwrap();
        assert!(
            stdout_text.contains("clip_test.mp4"),
            "stdout should report saved clip path: {stdout_text}"
        );
        assert!(
            err.is_empty(),
            "unexpected stderr: {:?}",
            String::from_utf8(err)
        );
        assert!(stopped.load(Ordering::Acquire));
    }

    #[test]
    fn interactive_loop_reports_empty_buffer_without_exiting() {
        let stopped = Arc::new(AtomicBool::new(false));
        let (backend, done_rx) = NotifyingBackend::new([], Arc::clone(&stopped));
        let saver = Arc::new(StubSaver::new());
        let mut app =
            App::start(Config::default(), backend, SharedSaver(Arc::clone(&saver))).unwrap();

        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("empty backend should reach EOF");

        let mut out = Vec::new();
        let mut err = Vec::new();
        let ok = run_interactive_loop(&mut app, Cursor::new("s\n?\nq\n"), &mut out, &mut err);

        assert!(ok);
        assert_eq!(saver.saved_count(), 0);
        let stderr_text = String::from_utf8(err).unwrap();
        assert!(
            stderr_text.to_lowercase().contains("empty"),
            "stderr should report empty buffer: {stderr_text}"
        );
    }

    #[test]
    fn interactive_loop_reports_backend_error_on_exit() {
        let stopped = Arc::new(AtomicBool::new(false));
        let (backend, done_rx) = NotifyingBackend::new(
            [FakeCaptureEvent::Error(ClipazError::CaptureStopped)],
            Arc::clone(&stopped),
        );
        let saver = Arc::new(StubSaver::new());
        let cfg = Config {
            output_dir: PathBuf::from("clips"),
            ..Config::default()
        };
        let mut app = App::start(cfg, backend, SharedSaver(Arc::clone(&saver))).unwrap();

        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("backend error should stop reader thread");

        let mut out = Vec::new();
        let mut err = Vec::new();
        let ok = run_interactive_loop(&mut app, Cursor::new("q\n"), &mut out, &mut err);

        assert!(!ok, "backend error should produce non-ok exit status");
        let stderr_text = String::from_utf8(err).unwrap();
        assert!(
            stderr_text.to_lowercase().contains("stopped"),
            "stderr should report capture error: {stderr_text}"
        );
    }

    #[test]
    fn interactive_loop_reports_backend_error_before_executing_save() {
        let stopped = Arc::new(AtomicBool::new(false));
        let (backend, done_rx) = NotifyingBackend::new(
            [FakeCaptureEvent::Error(ClipazError::CaptureStopped)],
            Arc::clone(&stopped),
        );
        let saver = Arc::new(StubSaver::new());
        let mut app =
            App::start(Config::default(), backend, SharedSaver(Arc::clone(&saver))).unwrap();

        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("backend error should stop reader thread");

        let mut out = Vec::new();
        let mut err = Vec::new();
        let ok = run_interactive_loop(&mut app, Cursor::new("s\n"), &mut out, &mut err);

        assert!(!ok);
        assert_eq!(
            saver.saved_count(),
            0,
            "save should not run after a terminal capture error"
        );
        let stderr_text = String::from_utf8(err).unwrap();
        assert!(
            stderr_text.to_lowercase().contains("stopped"),
            "stderr should report capture error: {stderr_text}"
        );
        assert!(
            !stderr_text.to_lowercase().contains("empty"),
            "stderr should not emit misleading empty-buffer message: {stderr_text}"
        );
    }

    #[test]
    fn interactive_loop_exits_cleanly_on_eof() {
        let stopped = Arc::new(AtomicBool::new(false));
        let (backend, done_rx) = NotifyingBackend::new([], Arc::clone(&stopped));
        let saver = Arc::new(StubSaver::new());
        let mut app =
            App::start(Config::default(), backend, SharedSaver(Arc::clone(&saver))).unwrap();

        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("empty backend should reach EOF");

        let mut out = Vec::new();
        let mut err = Vec::new();
        let ok = run_interactive_loop(&mut app, Cursor::new(""), &mut out, &mut err);

        assert!(ok);
        assert!(err.is_empty());
        assert!(stopped.load(Ordering::Acquire));
    }

    #[test]
    fn interactive_loop_prints_status_on_empty_line() {
        let stopped = Arc::new(AtomicBool::new(false));
        let (backend, done_rx) = NotifyingBackend::new(
            [FakeCaptureEvent::Chunk(b"12345".to_vec())],
            Arc::clone(&stopped),
        );
        let saver = Arc::new(StubSaver::new());
        let mut app =
            App::start(Config::default(), backend, SharedSaver(Arc::clone(&saver))).unwrap();

        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader should ingest chunk");

        let mut out = Vec::new();
        let mut err = Vec::new();
        let ok = run_interactive_loop(&mut app, Cursor::new("\nq\n"), &mut out, &mut err);

        assert!(ok);
        let stdout_text = String::from_utf8(out).unwrap();
        assert!(
            stdout_text.contains("5 bytes") && stdout_text.contains("1 chunks"),
            "empty line should print buffer stats: {stdout_text}"
        );
        assert!(err.is_empty());
    }

    #[test]
    fn interactive_loop_reports_save_failure_without_exiting() {
        struct FailingSaver;

        impl ClipSaver for FailingSaver {
            fn save(
                &self,
                _mpegts_bytes: &[u8],
                _output_dir: &Path,
            ) -> Result<ClipMetadata, ClipazError> {
                Err(ClipazError::SaveFailed {
                    exit_code: Some(1),
                    stderr: "ffmpeg failed".to_string(),
                })
            }
        }

        let stopped = Arc::new(AtomicBool::new(false));
        let (backend, done_rx) = NotifyingBackend::new(
            [FakeCaptureEvent::Chunk(b"data".to_vec())],
            Arc::clone(&stopped),
        );
        let mut app = App::start(Config::default(), backend, FailingSaver).unwrap();

        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader should ingest chunk");

        let mut out = Vec::new();
        let mut err = Vec::new();
        let ok = run_interactive_loop(&mut app, Cursor::new("s\n\nq\n"), &mut out, &mut err);

        assert!(ok);
        let stderr_text = String::from_utf8(err).unwrap();
        assert!(
            stderr_text.contains("ffmpeg failed"),
            "stderr should report save failure: {stderr_text}"
        );
        let stdout_text = String::from_utf8(out).unwrap();
        assert!(
            stdout_text.contains("4 bytes"),
            "loop should continue after save failure: {stdout_text}"
        );
    }

    #[test]
    fn interactive_loop_handles_stdin_read_error() {
        struct FailingReader;

        impl std::io::Read for FailingReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("stdin broken"))
            }
        }

        impl std::io::BufRead for FailingReader {
            fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
                Err(std::io::Error::other("stdin broken"))
            }

            fn consume(&mut self, _amt: usize) {}
        }

        let stopped = Arc::new(AtomicBool::new(false));
        let (backend, done_rx) = NotifyingBackend::new([], Arc::clone(&stopped));
        let saver = Arc::new(StubSaver::new());
        let mut app =
            App::start(Config::default(), backend, SharedSaver(Arc::clone(&saver))).unwrap();

        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("backend should finish");

        let mut out = Vec::new();
        let mut err = Vec::new();
        let ok = run_interactive_loop(&mut app, FailingReader, &mut out, &mut err);

        assert!(!ok);
        let stderr_text = String::from_utf8(err).unwrap();
        assert!(
            stderr_text.contains("stdin broken"),
            "stderr should report stdin error: {stderr_text}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn parse_os_args_rejects_non_utf8_without_panicking() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let bad_arg = OsString::from_vec(vec![0xff, 0xfe]);
        let err = super::parse_os_args([OsString::from("--output"), bad_arg]).unwrap_err();
        assert!(
            matches!(err, ClipazError::InvalidConfig(ref msg) if msg.contains("UTF-8")),
            "expected InvalidConfig mentioning UTF-8, got {err:?}"
        );
    }

    #[test]
    fn control_loop_handles_save_and_quit_events() {
        let stopped = Arc::new(AtomicBool::new(false));
        let (backend, done_rx) = NotifyingBackend::new(
            [FakeCaptureEvent::Chunk(b"mpegts-frame".to_vec())],
            Arc::clone(&stopped),
        );
        let saver = Arc::new(StubSaver::new());
        let mut app =
            App::start(Config::default(), backend, SharedSaver(Arc::clone(&saver))).unwrap();

        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader should ingest scripted chunk");

        let (tx, rx) = mpsc::channel();
        tx.send(super::ControlEvent::Save).unwrap();
        tx.send(super::ControlEvent::Quit).unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let ok = super::run_control_loop(&mut app, &rx, &mut out, &mut err);

        assert!(ok, "expected clean exit from control loop");
        assert_eq!(saver.saved_count(), 1);
        assert!(String::from_utf8(out).unwrap().contains("clip_test.mp4"));
        assert!(err.is_empty());
        assert!(stopped.load(Ordering::Acquire));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn map_signal_translates_sigusr1_to_save_and_sigint_sigterm_to_quit() {
        assert!(matches!(
            super::map_signal(signal_hook::consts::SIGUSR1),
            Some(super::ControlEvent::Save)
        ));
        assert!(matches!(
            super::map_signal(signal_hook::consts::SIGINT),
            Some(super::ControlEvent::Quit)
        ));
        assert!(matches!(
            super::map_signal(signal_hook::consts::SIGTERM),
            Some(super::ControlEvent::Quit)
        ));
        assert!(super::map_signal(signal_hook::consts::SIGCHLD).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn stdin_mode_distinguishes_foreground_background_and_headless() {
        assert_eq!(
            super::stdin_mode_from(true, true),
            super::StdinMode::Interactive
        );
        assert_eq!(
            super::stdin_mode_from(true, false),
            super::StdinMode::Background
        );
        assert_eq!(
            super::stdin_mode_from(false, false),
            super::StdinMode::Headless
        );
        assert_eq!(
            super::stdin_mode_from(false, true),
            super::StdinMode::Headless
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sigusr1_triggers_save_clip_without_blocking() {
        use std::sync::atomic::AtomicUsize;

        struct GateSaver {
            save_calls: AtomicUsize,
            first_entered_tx: Mutex<Option<mpsc::Sender<()>>>,
            first_release_rx: Mutex<mpsc::Receiver<()>>,
            second_done_tx: Mutex<Option<mpsc::Sender<()>>>,
        }

        impl ClipSaver for GateSaver {
            fn save(
                &self,
                mpegts_bytes: &[u8],
                output_dir: &Path,
            ) -> Result<ClipMetadata, ClipazError> {
                let call = self.save_calls.fetch_add(1, Ordering::AcqRel) + 1;
                if call == 1 {
                    if let Some(tx) = self.first_entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let _ = self.first_release_rx.lock().unwrap().recv();
                } else if call == 2
                    && let Some(tx) = self.second_done_tx.lock().unwrap().take()
                {
                    let _ = tx.send(());
                }
                Ok(ClipMetadata {
                    path: output_dir.join(format!("clip_{call}.mp4")),
                    bytes_written: mpegts_bytes.len() as u64,
                })
            }
        }

        struct ArcGateSaver(Arc<GateSaver>);

        impl ClipSaver for ArcGateSaver {
            fn save(
                &self,
                mpegts_bytes: &[u8],
                output_dir: &Path,
            ) -> Result<ClipMetadata, ClipazError> {
                self.0.save(mpegts_bytes, output_dir)
            }
        }

        let stopped = Arc::new(AtomicBool::new(false));
        let (backend, done_rx) = NotifyingBackend::new(
            [FakeCaptureEvent::Chunk(b"live-mpegts-chunk".to_vec())],
            Arc::clone(&stopped),
        );
        let (first_entered_tx, first_entered_rx) = mpsc::channel();
        let (first_release_tx, first_release_rx) = mpsc::channel();
        let (second_done_tx, second_done_rx) = mpsc::channel();
        let saver = Arc::new(GateSaver {
            save_calls: AtomicUsize::new(0),
            first_entered_tx: Mutex::new(Some(first_entered_tx)),
            first_release_rx: Mutex::new(first_release_rx),
            second_done_tx: Mutex::new(Some(second_done_tx)),
        });
        let mut app =
            App::start(Config::default(), backend, ArcGateSaver(Arc::clone(&saver))).unwrap();

        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader should ingest chunk");

        let (tx, rx) = mpsc::channel();
        let watcher = super::SignalWatcher::spawn(&[signal_hook::consts::SIGUSR1], tx.clone())
            .expect("signal watcher should register SIGUSR1");

        let mut out = Vec::new();
        let mut err = Vec::new();
        let ok = std::thread::scope(|scope| {
            let release_tx = first_release_tx;
            let app_ref = &mut app;
            let out_ref = &mut out;
            let err_ref = &mut err;
            let loop_handle =
                scope.spawn(move || super::run_control_loop(app_ref, &rx, out_ref, err_ref));

            // First SIGUSR1 must enter save_clip() via the live SignalWatcher -> rx -> control loop path.
            // SAFETY: `SIGUSR1` is registered with `signal_hook` above.
            assert_eq!(unsafe { libc::raise(signal_hook::consts::SIGUSR1) }, 0);
            first_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("first SIGUSR1 should trigger save_clip()");

            // While save_clip() is blocked, a second SIGUSR1 must not block the signal handler
            // and must be queued for execution once the first save completes.
            // SAFETY: `SIGUSR1` is still registered with `signal_hook`.
            assert_eq!(unsafe { libc::raise(signal_hook::consts::SIGUSR1) }, 0);
            release_tx.send(()).unwrap();
            second_done_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("second SIGUSR1 should trigger follow-up save_clip()");

            tx.send(super::ControlEvent::Quit).unwrap();
            loop_handle.join().unwrap()
        });

        watcher.stop();

        assert!(ok, "control loop should exit cleanly after SIGUSR1 saves");
        assert_eq!(saver.save_calls.load(Ordering::Acquire), 2);
        let stdout_text = String::from_utf8(out).unwrap();
        assert!(stdout_text.contains("clip_1.mp4") && stdout_text.contains("clip_2.mp4"));
        assert!(err.is_empty());
        assert!(stopped.load(Ordering::Acquire));
    }
}
