#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

use std::ffi::OsStr;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "linux")]
use std::sync::mpsc;
use std::sync::{Arc, OnceLock};
#[cfg(target_os = "linux")]
use std::thread;

use clipaz::app::App;
use clipaz::app_mutex::acquire_app_mutex;
#[cfg(target_os = "linux")]
use clipaz::capture::linux::LinuxCapture;
#[cfg(target_os = "windows")]
use clipaz::capture::windows::WindowsCapture;
#[cfg(target_os = "linux")]
use clipaz::engine::Command;
use clipaz::engine::{EngineHandle, Event, STARTING_SHUTDOWN_TIMEOUT};
use clipaz::error::ClipazError;
use clipaz::ffmpeg::resolve_ffmpeg_binary;
use clipaz::gui::{ClipazGui, WINDOW_TITLE, native_options};
#[cfg(target_os = "linux")]
use clipaz::hotkey_linux::PortalHotkeyWatcher;
use clipaz::saver::FfmpegSaver;
use clipaz::settings::Settings;
use eframe::egui;

const RECONNECT_ON_CAPTURE_END: bool = cfg!(target_os = "windows");

fn report_startup_error(msg: &str) {
    eprintln!("Error: {msg}");
    #[cfg(target_os = "windows")]
    {
        let _ = rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Error)
            .set_title(WINDOW_TITLE)
            .set_description(msg)
            .show();
    }
}

fn start_capture_app(ffmpeg: &OsStr, settings: &Settings) -> Result<App<FfmpegSaver>, ClipazError> {
    let config = settings.to_config();

    #[cfg(target_os = "linux")]
    {
        let backend = LinuxCapture::start(&config)?;
        App::start(config, backend, FfmpegSaver::with_binary(ffmpeg))
    }

    #[cfg(target_os = "windows")]
    {
        let backend = WindowsCapture::start(ffmpeg, &config, settings.monitor)?;
        App::start(config, backend, FfmpegSaver::with_binary(ffmpeg))
    }

    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = (ffmpeg, config);
        Err(ClipazError::CaptureStart(
            "live desktop capture is only supported on Linux and Windows".to_string(),
        ))
    }
}

#[cfg(target_os = "linux")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SignalAction {
    Save,
    CloseWindow,
}

#[cfg(target_os = "linux")]
fn map_signal(sig: i32) -> Option<SignalAction> {
    match sig {
        signal_hook::consts::SIGUSR1 => Some(SignalAction::Save),
        signal_hook::consts::SIGINT | signal_hook::consts::SIGTERM => {
            Some(SignalAction::CloseWindow)
        }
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
    fn spawn<F>(
        signals: &[i32],
        engine_tx: mpsc::Sender<Command>,
        mut on_close: F,
    ) -> Result<Self, ClipazError>
    where
        F: FnMut() + Send + 'static,
    {
        let mut signal_iter = signal_hook::iterator::Signals::new(signals)?;
        let handle = signal_iter.handle();
        let thread = thread::Builder::new()
            .name("clipaz-signals".to_string())
            .spawn(move || {
                for sig in signal_iter.forever() {
                    match map_signal(sig) {
                        Some(SignalAction::Save) => {
                            if engine_tx.send(Command::Save).is_err() {
                                break;
                            }
                        }
                        Some(SignalAction::CloseWindow) => {
                            on_close();
                            break;
                        }
                        None => {}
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
fn register_shutdown_signals(
    signals: &[i32],
    close_requested: &Arc<AtomicBool>,
) -> Result<(), std::io::Error> {
    // Register conditional shutdown BEFORE `flag::register` so the first signal
    // only arms `close_requested` (taking the clean exit), and a second signal
    // forces immediate exit with `128 + sig`, even after the watcher has stopped.
    for &sig in signals {
        signal_hook::flag::register_conditional_shutdown(
            sig,
            128 + sig,
            Arc::clone(close_requested),
        )?;
        signal_hook::flag::register(sig, Arc::clone(close_requested))?;
    }
    Ok(())
}

/// Plays a Windows system sound on save success or failure.
///
/// No-op on non-Windows platforms and for [`Event::Changed`].
fn play_event_sound(event: Event) {
    #[cfg(target_os = "windows")]
    {
        if let Some(sound) = sound_for_event(event) {
            // SAFETY: `MessageBeep` is a stateless Win32 API that queues an
            // asynchronous system sound for any valid `MESSAGEBOX_STYLE` flag
            // and is safe to call from any thread with no pointer preconditions.
            unsafe {
                windows_sys::Win32::System::Diagnostics::Debug::MessageBeep(sound);
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = event;
}

#[cfg(target_os = "windows")]
fn sound_for_event(
    event: Event,
) -> Option<windows_sys::Win32::UI::WindowsAndMessaging::MESSAGEBOX_STYLE> {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONASTERISK, MB_ICONHAND};

    match event {
        Event::Saved => Some(MB_ICONASTERISK),
        Event::SaveFailed => Some(MB_ICONHAND),
        Event::Changed => None,
    }
}

fn main() -> ExitCode {
    acquire_app_mutex();
    let ffmpeg = resolve_ffmpeg_binary();
    let egui_ctx_slot: Arc<OnceLock<egui::Context>> = Arc::new(OnceLock::new());
    let repaint_ctx = Arc::clone(&egui_ctx_slot);

    let mut engine = match EngineHandle::spawn(
        move |settings| start_capture_app(&ffmpeg, settings),
        move |event: Event| {
            play_event_sound(event);
            if let Some(ctx) = repaint_ctx.get() {
                ctx.request_repaint();
            }
        },
        RECONNECT_ON_CAPTURE_END,
    ) {
        Ok(handle) => handle,
        Err(err) => {
            report_startup_error(&format!("failed to start capture engine: {err}"));
            return ExitCode::FAILURE;
        }
    };

    #[cfg(target_os = "windows")]
    clipaz::hotkey::install_event_handler(engine.sender());

    let close_requested = Arc::new(AtomicBool::new(false));

    #[cfg(target_os = "linux")]
    let signal_watcher = {
        use signal_hook::consts::{SIGINT, SIGTERM, SIGUSR1};

        if let Err(err) = register_shutdown_signals(&[SIGINT, SIGTERM], &close_requested) {
            report_startup_error(&format!("failed to register signal handlers: {err}"));
            engine.shutdown_with_starting_timeout(STARTING_SHUTDOWN_TIMEOUT);
            return ExitCode::FAILURE;
        }

        let close_flag = Arc::clone(&close_requested);
        let signal_ctx = Arc::clone(&egui_ctx_slot);
        match SignalWatcher::spawn(&[SIGUSR1, SIGINT, SIGTERM], engine.sender(), move || {
            close_flag.store(true, Ordering::SeqCst);
            if let Some(ctx) = signal_ctx.get() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                ctx.request_repaint();
            }
        }) {
            Ok(watcher) => watcher,
            Err(err) => {
                report_startup_error(&format!("failed to register signal handlers: {err}"));
                engine.shutdown_with_starting_timeout(STARTING_SHUTDOWN_TIMEOUT);
                return ExitCode::FAILURE;
            }
        }
    };

    #[cfg(target_os = "linux")]
    let hotkey_watcher = {
        let hotkey_ctx = Arc::clone(&egui_ctx_slot);
        PortalHotkeyWatcher::spawn(engine.sender(), move || {
            if let Some(ctx) = hotkey_ctx.get() {
                ctx.request_repaint();
            }
        })
    };
    #[cfg(target_os = "linux")]
    let hotkey_handle = hotkey_watcher.handle();

    let engine_tx = engine.sender();
    let shared_status = engine.shared_status();
    let creator_ctx = Arc::clone(&egui_ctx_slot);
    let creator_close = Arc::clone(&close_requested);

    let ui_result = eframe::run_native(
        WINDOW_TITLE,
        native_options(),
        Box::new(move |cc| {
            let _ = creator_ctx.set(cc.egui_ctx.clone());
            if creator_close.load(Ordering::Acquire) {
                cc.egui_ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Ok(Box::new(ClipazGui::new(
                cc,
                engine_tx,
                shared_status,
                creator_close,
                #[cfg(target_os = "linux")]
                hotkey_handle,
            )))
        }),
    );

    #[cfg(target_os = "linux")]
    {
        signal_watcher.stop();
        hotkey_watcher.stop();
    }

    engine.shutdown_with_starting_timeout(STARTING_SHUTDOWN_TIMEOUT);

    if let Err(err) = ui_result {
        report_startup_error(&err.to_string());
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;
    use std::time::Duration;

    use clipaz::app::App;
    use clipaz::capture::CaptureBackend;
    use clipaz::capture::fake::{FakeCaptureBackend, FakeCaptureEvent};
    use clipaz::engine::{Command, EngineHandle};
    use clipaz::error::ClipazError;
    use clipaz::saver::{ClipMetadata, ClipSaver};
    use clipaz::settings::Settings;

    use super::{SignalAction, SignalWatcher, map_signal, register_shutdown_signals};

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

    #[test]
    fn map_signal_translates_sigusr1_to_save_and_sigint_sigterm_to_close_window() {
        assert_eq!(
            map_signal(signal_hook::consts::SIGUSR1),
            Some(SignalAction::Save)
        );
        assert_eq!(
            map_signal(signal_hook::consts::SIGINT),
            Some(SignalAction::CloseWindow)
        );
        assert_eq!(
            map_signal(signal_hook::consts::SIGTERM),
            Some(SignalAction::CloseWindow)
        );
        assert_eq!(map_signal(signal_hook::consts::SIGCHLD), None);
    }

    #[test]
    fn sigterm_invokes_close_callback() {
        let (engine_tx, _engine_rx) = mpsc::channel();
        let (closed_tx, closed_rx) = mpsc::channel();

        let watcher = SignalWatcher::spawn(&[signal_hook::consts::SIGTERM], engine_tx, move || {
            let _ = closed_tx.send(());
        })
        .expect("signal watcher should register SIGTERM");

        // SAFETY: `SIGTERM` is registered with `signal_hook` above.
        assert_eq!(unsafe { libc::raise(signal_hook::consts::SIGTERM) }, 0);
        closed_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("SIGTERM should invoke on_close callback");

        watcher.stop();
    }

    #[test]
    fn first_sigterm_arms_clean_exit_and_second_forces_exit() {
        use std::io::Write;
        use std::process::Command as ProcessCommand;

        const CHILD_ENV: &str = "CLIPAZ_TEST_DOUBLE_SIGNAL_CHILD";
        let sig = signal_hook::consts::SIGTERM;

        if std::env::var_os(CHILD_ENV).is_some() {
            let close_requested = Arc::new(AtomicBool::new(false));
            register_shutdown_signals(&[sig], &close_requested)
                .expect("register_shutdown_signals should succeed");

            // First SIGTERM must leave the process alive and set `close_requested`.
            // SAFETY: `SIGTERM` is registered with `signal_hook` above.
            assert_eq!(unsafe { libc::raise(sig) }, 0);
            assert!(
                close_requested.load(Ordering::SeqCst),
                "first SIGTERM must arm close_requested"
            );
            println!("FIRST_SIGNAL_ARMED");
            // Flush before the second signal calls `_exit` without flushing stdio.
            let _ = std::io::stdout().flush();

            // Second SIGTERM must immediately exit with `128 + sig`.
            // SAFETY: `SIGTERM` is still registered with `signal_hook`.
            let _ = unsafe { libc::raise(sig) };
            std::process::exit(99);
        }

        let exe = std::env::current_exe().expect("resolve current test binary");
        let output = ProcessCommand::new(exe)
            .args([
                "--exact",
                "tests::first_sigterm_arms_clean_exit_and_second_forces_exit",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .output()
            .expect("spawn child test process");

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stdout.contains("FIRST_SIGNAL_ARMED"),
            "first SIGTERM must leave process alive with flag armed; status={:?}, stdout={stdout:?}, stderr={stderr:?}",
            output.status
        );
        assert_eq!(
            output.status.code(),
            Some(128 + sig),
            "second SIGTERM must force exit with 128 + SIGTERM; stdout={stdout:?}, stderr={stderr:?}"
        );
    }

    #[test]
    fn sigusr1_triggers_save_clip_without_blocking() {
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
        let mut backend_opt = Some(backend);

        let (first_entered_tx, first_entered_rx) = mpsc::channel();
        let (first_release_tx, first_release_rx) = mpsc::channel();
        let (second_done_tx, second_done_rx) = mpsc::channel();
        let saver = Arc::new(GateSaver {
            save_calls: AtomicUsize::new(0),
            first_entered_tx: Mutex::new(Some(first_entered_tx)),
            first_release_rx: Mutex::new(first_release_rx),
            second_done_tx: Mutex::new(Some(second_done_tx)),
        });
        let saver_for_start = Arc::clone(&saver);

        let mut engine = EngineHandle::spawn(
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
            |_ev| {},
            false,
        )
        .expect("engine thread should spawn");

        assert!(engine.send(Command::Start(Settings::default())));
        done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader should ingest chunk");

        // Observe commands emitted by SignalWatcher before forwarding them to the engine,
        // proving the watcher queues a second Save while the first save is still blocked.
        let (sig_tx, sig_rx) = mpsc::channel();
        let (queued_tx, queued_rx) = mpsc::channel();
        let engine_tx = engine.sender();
        let forwarder = thread::spawn(move || {
            while let Ok(cmd) = sig_rx.recv() {
                let _ = engine_tx.send(cmd);
                let _ = queued_tx.send(());
            }
        });

        let watcher = SignalWatcher::spawn(&[signal_hook::consts::SIGUSR1], sig_tx, || {})
            .expect("signal watcher should register SIGUSR1");

        // First SIGUSR1 must enter save_clip() via SignalWatcher -> Command::Save -> Engine.
        // SAFETY: `SIGUSR1` is registered with `signal_hook` above.
        assert_eq!(unsafe { libc::raise(signal_hook::consts::SIGUSR1) }, 0);
        queued_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first SIGUSR1 should be dispatched by SignalWatcher");
        first_entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first SIGUSR1 should trigger save_clip()");

        // While the first save is still blocked on the engine thread, a second SIGUSR1 must
        // be dispatched by SignalWatcher BEFORE releasing the first save.
        // SAFETY: `SIGUSR1` is still registered with `signal_hook`.
        assert_eq!(unsafe { libc::raise(signal_hook::consts::SIGUSR1) }, 0);
        queued_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("second SIGUSR1 must be queued without waiting for the first save");

        first_release_tx.send(()).unwrap();
        second_done_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("second SIGUSR1 should trigger follow-up save_clip()");

        watcher.stop();
        forwarder.join().unwrap();
        engine.shutdown();

        assert_eq!(saver.save_calls.load(Ordering::Acquire), 2);
        assert!(stopped.load(Ordering::Acquire));
    }
}

#[cfg(all(test, target_os = "windows"))]
mod windows_tests {
    use clipaz::engine::Event;

    use super::sound_for_event;

    #[test]
    fn save_and_failure_use_distinct_windows_sounds() {
        let saved = sound_for_event(Event::Saved).expect("Saved should map to a system sound");
        let failed =
            sound_for_event(Event::SaveFailed).expect("SaveFailed should map to a system sound");
        assert_ne!(saved, failed);
        assert_eq!(sound_for_event(Event::Changed), None);
    }
}
