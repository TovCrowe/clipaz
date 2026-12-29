use std::ffi::OsString;
use std::io::{self, BufRead, Write};
use std::process::ExitCode;

use clipaz::app::App;
use clipaz::capture::test_pattern::TestPatternCapture;
use clipaz::cli::{CliOptions, parse_args, usage};
use clipaz::error::ClipazError;
use clipaz::saver::{ClipSaver, FfmpegSaver};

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

fn run_interactive_loop<R: BufRead, W: Write, E: Write, S: ClipSaver>(
    app: &mut App<S>,
    mut reader: R,
    out: &mut W,
    err: &mut E,
) -> bool {
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                if app.last_error().is_some() {
                    break;
                }

                let cmd = line.trim();
                if cmd.eq_ignore_ascii_case("s") || cmd.eq_ignore_ascii_case("save") {
                    match app.save_clip() {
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
                    }
                } else if cmd.eq_ignore_ascii_case("q") || cmd.eq_ignore_ascii_case("quit") {
                    break;
                } else if cmd.is_empty() {
                    let stats = app.stats();
                    let _ = writeln!(
                        out,
                        "Buffered: {} bytes ({} chunks)",
                        stats.total_bytes, stats.chunk_count
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "Unknown command '{cmd}'. Type 's' to save or 'q' to quit."
                    );
                }

                if app.last_error().is_some() {
                    break;
                }
            }
            Err(io_err) => {
                let _ = writeln!(err, "Input error: {io_err}");
                app.shutdown();
                return false;
            }
        }
    }

    app.shutdown();

    if let Some(capture_err) = app.last_error() {
        let _ = writeln!(err, "Capture error: {capture_err}");
        return false;
    }

    true
}

fn main() -> ExitCode {
    let options = match parse_os_args(std::env::args_os().skip(1)) {
        Ok(opts) => opts,
        Err(err) => {
            eprintln!("Error: {err}\n\n{}", usage());
            return ExitCode::FAILURE;
        }
    };

    if !options.test_pattern {
        eprintln!(
            "Error: live desktop capture is not yet implemented; run with --test-pattern\n\n{}",
            usage()
        );
        return ExitCode::FAILURE;
    }

    let backend = match TestPatternCapture::start(&options.config) {
        Ok(backend) => backend,
        Err(err) => {
            eprintln!("Error: {err}");
            return ExitCode::FAILURE;
        }
    };

    let cfg = options.config;
    let startup_banner = format!(
        "clipaz recording (test-pattern): {}s buffer, {} MiB cap, {} fps, {} kbps -> {}",
        cfg.buffer_duration.as_secs(),
        cfg.max_buffer_bytes / (1024 * 1024),
        cfg.fps,
        cfg.bitrate_kbps,
        cfg.output_dir.display()
    );

    let mut app = match App::start(cfg, backend, FfmpegSaver::new()) {
        Ok(app) => app,
        Err(err) => {
            eprintln!("Error: {err}");
            return ExitCode::FAILURE;
        }
    };

    println!("{startup_banner}");
    // Note: Ctrl+C relies on terminal process-group SIGINT until Slice 6 wires `signal-hook`.
    println!("Controls: [s] save clip, [Enter] status, [q] or Ctrl+C quit");

    let stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    let ok = run_interactive_loop(&mut app, stdin.lock(), &mut stdout, &mut stderr);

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
}
