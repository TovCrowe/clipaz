use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::capture::{CaptureBackend, ChildStream, StopHandle, StreamRead};
use crate::config::Config;
use crate::error::ClipazError;

/// Hardware H.264 encoders probed in preference order before falling back to software `libx264`.
const HARDWARE_ENCODERS: [&str; 3] = ["h264_nvenc", "h264_amf", "h264_qsv"];

/// Software H.264 fallback encoder used when no hardware encoder probe succeeds.
const FALLBACK_ENCODER: &str = "libx264";

/// Maximum time allowed for a single five-frame encoder probe before killing it.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum trailing bytes read from the `ffmpeg` stderr log when extracting the last error line.
const MAX_LOG_TAIL_BYTES: u64 = 64 * 1024;

/// Cached encoder selected for the process's resolved `ffmpeg` binary, kept until the process exits.
static CACHED_ENCODER: OnceLock<&'static str> = OnceLock::new();

/// Builds the `ffmpeg` arguments for capturing a Windows desktop monitor via `ddagrab`
/// and streaming H.264 MPEG-TS bytes to stdout (`pipe:1`).
///
/// Keyframe interval is set to one second (`-g <fps>`) and `-bsf:v dump_extra` repeats
/// SPS/PPS headers on keyframes so mid-stream ring-buffer slices remain playable. Only
/// `libx264` receives `-preset veryfast`.
pub fn build_args(encoder: &str, monitor: u32, config: &Config) -> Vec<String> {
    let mut args = vec![
        "-hide_banner".to_string(),
        "-loglevel".to_string(),
        "error".to_string(),
        "-f".to_string(),
        "lavfi".to_string(),
        "-i".to_string(),
        format!(
            "ddagrab=output_idx={monitor}:framerate={},hwdownload,format=bgra",
            config.fps
        ),
        "-vf".to_string(),
        "format=nv12".to_string(),
        "-c:v".to_string(),
        encoder.to_string(),
    ];

    if encoder == FALLBACK_ENCODER {
        args.push("-preset".to_string());
        args.push("veryfast".to_string());
    }

    args.extend([
        "-b:v".to_string(),
        format!("{}k", config.bitrate_kbps),
        "-g".to_string(),
        config.fps.to_string(),
        "-bsf:v".to_string(),
        "dump_extra".to_string(),
        "-f".to_string(),
        "mpegts".to_string(),
        "pipe:1".to_string(),
    ]);

    args
}

/// Builds the `ffmpeg` arguments for a five-frame probe encode of `encoder` to null output.
pub fn probe_args(encoder: &str) -> Vec<String> {
    vec![
        "-hide_banner".to_string(),
        "-loglevel".to_string(),
        "error".to_string(),
        "-f".to_string(),
        "lavfi".to_string(),
        "-i".to_string(),
        "color=c=black:s=256x256:r=30".to_string(),
        "-vf".to_string(),
        "format=nv12".to_string(),
        "-frames:v".to_string(),
        "5".to_string(),
        "-c:v".to_string(),
        encoder.to_string(),
        "-f".to_string(),
        "null".to_string(),
        "-".to_string(),
    ]
}

/// Selects the first working hardware H.264 encoder in preference order
/// (`h264_nvenc`, `h264_amf`, `h264_qsv`), falling back to `libx264`.
pub fn pick_encoder(mut works: impl FnMut(&str) -> bool) -> &'static str {
    for encoder in HARDWARE_ENCODERS {
        if works(encoder) {
            return encoder;
        }
    }
    FALLBACK_ENCODER
}

struct ProbeChildGuard(Option<Child>);

impl ProbeChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.0.as_mut().and_then(|child| child.stdout.take())
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let Some(child) = self.0.as_mut() else {
            return Ok(None);
        };
        let status = child.try_wait()?;
        if status.is_some() {
            self.0 = None;
        }
        Ok(status)
    }

    fn kill_and_reap(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for ProbeChildGuard {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

fn wait_for_probe_exit(
    guard: &mut ProbeChildGuard,
    stdout_eof: &mpsc::Receiver<()>,
    deadline: Instant,
) -> bool {
    let remaining = deadline.saturating_duration_since(Instant::now());
    match stdout_eof.recv_timeout(remaining) {
        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => loop {
            match guard.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return false;
                    }
                    thread::sleep(left.min(Duration::from_millis(5)));
                }
                Err(_) => return false,
            }
        },
        Err(mpsc::RecvTimeoutError::Timeout) => {
            matches!(guard.try_wait(), Ok(Some(status)) if status.success())
        }
    }
}

/// Runs a probe command and reports whether it exited with status 0 within `timeout`.
///
/// If the process exceeds `timeout`, it is killed and reaped and this returns `Ok(false)`.
///
/// # Errors
/// Returns [`io::Error`] if `program` cannot be spawned.
pub(crate) fn run_probe_command(
    program: &OsStr,
    args: &[String],
    timeout: Duration,
) -> Result<bool, io::Error> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    crate::hide_console_window(&mut cmd);

    let child = cmd.spawn()?;
    let mut guard = ProbeChildGuard::new(child);
    let Some(mut stdout) = guard.take_stdout() else {
        return Ok(false);
    };

    let Some(deadline) = Instant::now().checked_add(timeout) else {
        return Ok(false);
    };
    let (done_tx, done_rx) = mpsc::channel();

    let result = thread::scope(|scope| {
        // Move `guard` inside the scope so that even on unwind it kills and reaps the
        // child (closing stdout) before `thread::scope` joins the drainer thread.
        let mut guard = guard;
        scope.spawn(move || {
            let _ = io::copy(&mut stdout, &mut io::sink());
            let _ = done_tx.send(());
        });

        let outcome = wait_for_probe_exit(&mut guard, &done_rx, deadline);
        guard.kill_and_reap();
        outcome
    });

    Ok(result)
}

fn missing_ffmpeg_error(program: &OsStr, detail: impl fmt::Display) -> ClipazError {
    ClipazError::CaptureStart(format!(
        "failed to run ffmpeg '{}' ({detail}); put ffmpeg.exe next to clipaz.exe or reinstall clipaz",
        program.to_string_lossy()
    ))
}

fn resolve_encoder(
    program: &OsStr,
    cache: Option<&OnceLock<&'static str>>,
) -> Result<&'static str, ClipazError> {
    if let Some(slot) = cache
        && let Some(&encoder) = slot.get()
    {
        return Ok(encoder);
    }

    let mut spawn_err: Option<io::Error> = None;
    let encoder = pick_encoder(|candidate| {
        if spawn_err.is_some() {
            return false;
        }
        let args = probe_args(candidate);
        match run_probe_command(program, &args, PROBE_TIMEOUT) {
            Ok(works) => works,
            Err(err) => {
                spawn_err = Some(err);
                false
            }
        }
    });

    if let Some(err) = spawn_err {
        return Err(missing_ffmpeg_error(program, err));
    }

    if let Some(slot) = cache {
        let _ = slot.set(encoder);
    }
    Ok(encoder)
}

fn default_log_path() -> PathBuf {
    std::env::temp_dir().join(format!("clipaz-ffmpeg-{}.log", std::process::id()))
}

fn read_last_log_line(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len > MAX_LOG_TAIL_BYTES {
        let offset = i64::try_from(MAX_LOG_TAIL_BYTES).ok()?;
        file.seek(SeekFrom::End(-offset)).ok()?;
    }
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    text.lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(ToOwned::to_owned)
}

/// Windows live [`CaptureBackend`] backed by `ffmpeg` (`ddagrab`) streaming MPEG-TS over stdout.
///
/// Always kills and reaps the child process and deletes its stderr log file in [`Drop`].
pub struct WindowsCapture {
    stream: ChildStream,
    log_path: PathBuf,
}

impl fmt::Debug for WindowsCapture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowsCapture")
            .field("stopped", &self.stream.is_stopped())
            .field("log_path", &self.log_path)
            .finish_non_exhaustive()
    }
}

impl WindowsCapture {
    /// Validates `config`, selects (and caches) a working H.264 encoder, and spawns `program`
    /// capturing `monitor`.
    ///
    /// Encoder selection is cached process-wide and assumes callers pass the same resolved
    /// `ffmpeg` binary across starts and reconnects.
    ///
    /// # Errors
    /// Returns [`ClipazError::InvalidConfig`] if `config` is invalid, or
    /// [`ClipazError::CaptureStart`] if `program` cannot be run or the stderr log file
    /// cannot be created.
    pub fn start(program: &OsStr, config: &Config, monitor: u32) -> Result<Self, ClipazError> {
        Self::start_inner(
            program,
            config,
            monitor,
            default_log_path(),
            Some(&CACHED_ENCODER),
        )
    }

    pub(crate) fn start_inner(
        program: &OsStr,
        config: &Config,
        monitor: u32,
        log_path: PathBuf,
        cache: Option<&OnceLock<&'static str>>,
    ) -> Result<Self, ClipazError> {
        config.validate()?;
        let encoder = resolve_encoder(program, cache)?;
        let args = build_args(encoder, monitor, config);
        Self::spawn_with_log(program, &args, log_path)
    }

    pub(crate) fn spawn_with_log(
        program: &OsStr,
        args: &[String],
        log_path: PathBuf,
    ) -> Result<Self, ClipazError> {
        let log_file = File::create(&log_path).map_err(|err| {
            ClipazError::CaptureStart(format!(
                "failed to create ffmpeg log file '{}': {err}",
                log_path.display()
            ))
        })?;

        let spawn_result = {
            let mut cmd = Command::new(program);
            cmd.args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::from(log_file));
            ChildStream::spawn_command(&mut cmd)
        };

        // `cmd` (and its `Stdio` handle to `log_path`) is dropped before any cleanup remove.
        let stream = match spawn_result {
            Ok(stream) => stream,
            Err(ClipazError::CaptureStart(detail)) => {
                let _ = fs::remove_file(&log_path);
                return Err(missing_ffmpeg_error(program, detail));
            }
            Err(err) => {
                let _ = fs::remove_file(&log_path);
                return Err(err);
            }
        };

        Ok(Self { stream, log_path })
    }
}

impl CaptureBackend for WindowsCapture {
    fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, ClipazError> {
        match self.stream.read_outcome(buf)? {
            StreamRead::Bytes(n) => Ok(n),
            StreamRead::Stopped => Ok(0),
            StreamRead::Exited(status) => {
                let reason = read_last_log_line(&self.log_path).unwrap_or_else(|| {
                    match status.and_then(|s| s.code()) {
                        Some(code) => format!("ffmpeg exited unexpectedly (exit code {code})"),
                        None => "ffmpeg exited unexpectedly".to_string(),
                    }
                });
                Err(ClipazError::CaptureStart(reason))
            }
        }
    }

    fn stop(&mut self) {
        self.stream.stop();
        let _ = fs::remove_file(&self.log_path);
    }

    fn stop_handle(&self) -> Option<StopHandle> {
        Some(self.stream.stop_handle())
    }
}

impl Drop for WindowsCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use super::*;

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "clipaz-win-capture-test-{}-{}-{}",
                std::process::id(),
                label,
                id
            ));
            fs::create_dir_all(&path).expect("create isolated test dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn sample_config() -> Config {
        Config {
            buffer_duration: Duration::from_secs(30),
            max_buffer_bytes: 256 * 1024 * 1024,
            fps: 60,
            bitrate_kbps: 12_000,
            output_dir: PathBuf::from("clips"),
        }
    }

    fn has_arg_pair(args: &[String], flag: &str, value: &str) -> bool {
        args.windows(2).any(|w| w[0] == flag && w[1] == value)
    }

    #[cfg(unix)]
    fn sleep_command() -> (&'static str, Vec<String>) {
        (
            "/bin/sh",
            vec!["-c".to_string(), "exec sleep 60".to_string()],
        )
    }

    #[cfg(windows)]
    fn sleep_command() -> (&'static str, Vec<String>) {
        (
            "ping",
            vec!["-n".to_string(), "60".to_string(), "127.0.0.1".to_string()],
        )
    }

    #[cfg(unix)]
    fn exit_command(code: i32) -> (&'static str, Vec<String>) {
        ("/bin/sh", vec!["-c".to_string(), format!("exit {code}")])
    }

    #[cfg(windows)]
    fn exit_command(code: i32) -> (&'static str, Vec<String>) {
        ("cmd", vec!["/C".to_string(), format!("exit /b {code}")])
    }

    #[cfg(unix)]
    fn stderr_and_exit_command(lines: &[&str], exit_code: i32) -> (&'static str, Vec<String>) {
        let mut script = String::new();
        for line in lines {
            script.push_str(&format!("printf '%s\\n' '{line}' >&2; "));
        }
        script.push_str(&format!("exit {exit_code}"));
        ("/bin/sh", vec!["-c".to_string(), script])
    }

    #[cfg(windows)]
    fn stderr_and_exit_command(lines: &[&str], exit_code: i32) -> (&'static str, Vec<String>) {
        let mut script = String::new();
        for line in lines {
            if !script.is_empty() {
                script.push_str(" & ");
            }
            if line.is_empty() {
                script.push_str("echo. 1>&2");
            } else {
                script.push_str(&format!("echo {line} 1>&2"));
            }
        }
        if !script.is_empty() {
            script.push_str(" & ");
        }
        script.push_str(&format!("exit /b {exit_code}"));
        ("cmd", vec!["/C".to_string(), script])
    }

    #[test]
    fn args_contain_monitor_fps_bitrate_and_encoder() {
        let cfg = Config {
            fps: 30,
            bitrate_kbps: 8_500,
            ..sample_config()
        };
        let args = build_args("h264_nvenc", 2, &cfg);

        assert_eq!(
            args,
            vec![
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "ddagrab=output_idx=2:framerate=30,hwdownload,format=bgra",
                "-vf",
                "format=nv12",
                "-c:v",
                "h264_nvenc",
                "-b:v",
                "8500k",
                "-g",
                "30",
                "-bsf:v",
                "dump_extra",
                "-f",
                "mpegts",
                "pipe:1",
            ]
        );
    }

    #[test]
    fn args_set_one_second_keyframes_and_repeat_headers() {
        let cfg_60 = sample_config();
        let args_60 = build_args("h264_qsv", 0, &cfg_60);
        assert!(has_arg_pair(&args_60, "-g", "60"));
        assert!(has_arg_pair(&args_60, "-bsf:v", "dump_extra"));

        let cfg_144 = Config {
            fps: 144,
            ..sample_config()
        };
        let args_144 = build_args("libx264", 0, &cfg_144);
        assert!(has_arg_pair(&args_144, "-g", "144"));
        assert!(has_arg_pair(&args_144, "-bsf:v", "dump_extra"));
    }

    #[test]
    fn only_libx264_gets_a_preset() {
        let cfg = sample_config();

        let x264_args = build_args("libx264", 0, &cfg);
        assert!(
            has_arg_pair(&x264_args, "-preset", "veryfast"),
            "libx264 should include -preset veryfast: {x264_args:?}"
        );

        for hw_encoder in ["h264_nvenc", "h264_amf", "h264_qsv"] {
            let args = build_args(hw_encoder, 0, &cfg);
            assert!(
                !args.iter().any(|arg| arg == "-preset"),
                "{hw_encoder} must not include -preset: {args:?}"
            );
        }
    }

    #[test]
    fn probe_args_encode_five_frames_to_null_output() {
        let args = probe_args("h264_nvenc");

        assert!(has_arg_pair(&args, "-frames:v", "5"), "args: {args:?}");
        assert!(has_arg_pair(&args, "-c:v", "h264_nvenc"), "args: {args:?}");
        assert!(has_arg_pair(&args, "-f", "lavfi"), "args: {args:?}");
        assert!(has_arg_pair(&args, "-vf", "format=nv12"), "args: {args:?}");
        assert!(
            args.windows(3)
                .any(|w| w[0] == "-f" && w[1] == "null" && w[2] == "-"),
            "probe_args must write to null output (`-f null -`): {args:?}"
        );
    }

    #[test]
    fn pick_encoder_returns_first_working_in_order() {
        let mut probed = Vec::new();
        let chosen = pick_encoder(|enc| {
            probed.push(enc.to_string());
            true
        });
        assert_eq!(chosen, "h264_nvenc");
        assert_eq!(probed, vec!["h264_nvenc"]);

        let mut probed = Vec::new();
        let chosen = pick_encoder(|enc| {
            probed.push(enc.to_string());
            enc == "h264_amf" || enc == "h264_qsv"
        });
        assert_eq!(chosen, "h264_amf");
        assert_eq!(probed, vec!["h264_nvenc", "h264_amf"]);

        let mut probed = Vec::new();
        let chosen = pick_encoder(|enc| {
            probed.push(enc.to_string());
            enc == "h264_qsv"
        });
        assert_eq!(chosen, "h264_qsv");
        assert_eq!(probed, vec!["h264_nvenc", "h264_amf", "h264_qsv"]);
    }

    #[test]
    fn pick_encoder_falls_back_to_libx264() {
        let mut probed = Vec::new();
        let chosen = pick_encoder(|enc| {
            probed.push(enc.to_string());
            false
        });
        assert_eq!(chosen, "libx264");
        assert_eq!(probed, vec!["h264_nvenc", "h264_amf", "h264_qsv"]);
    }

    #[test]
    fn probe_that_times_out_is_killed_and_does_not_work() {
        let (program, args) = sleep_command();
        let start = Instant::now();
        let works = run_probe_command(OsStr::new(program), &args, Duration::from_millis(150))
            .expect("probe command should spawn");
        let elapsed = start.elapsed();

        assert!(!works, "timed-out probe must report not working");
        assert!(
            elapsed < Duration::from_secs(5),
            "timed-out probe should be killed promptly, took {elapsed:?}"
        );

        #[cfg(unix)]
        {
            // Confirm the timed-out child PID is actually killed and reaped (not alive/zombie).
            let dir = TestDir::new("probe-pid");
            let pid_file = dir.path().join("child.pid");
            let pid_args = vec![
                "-c".to_string(),
                format!(
                    "printf '%s' \"$$\" > '{}'; exec sleep 60",
                    pid_file.display()
                ),
            ];
            let works =
                run_probe_command(OsStr::new("/bin/sh"), &pid_args, Duration::from_millis(300))
                    .expect("probe command should spawn");
            assert!(!works);

            let raw_pid = fs::read_to_string(&pid_file).expect("child should have written its PID");
            let pid: u32 = raw_pid.trim().parse().expect("valid numeric PID");
            let alive = std::process::Command::new("/bin/sh")
                .args(["-c", &format!("kill -0 {pid} 2>/dev/null")])
                .status()
                .expect("invoke kill -0")
                .success();
            assert!(
                !alive,
                "timed-out probe PID {pid} must be killed and reaped"
            );
        }
    }

    #[test]
    fn probe_reports_exit_status_accurately() {
        let (ok_prog, ok_args) = exit_command(0);
        assert!(
            run_probe_command(OsStr::new(ok_prog), &ok_args, Duration::from_secs(5))
                .expect("zero-exit probe should spawn")
        );

        let (fail_prog, fail_args) = exit_command(1);
        assert!(
            !run_probe_command(OsStr::new(fail_prog), &fail_args, Duration::from_secs(5))
                .expect("non-zero-exit probe should spawn")
        );
    }

    #[test]
    fn unexpected_exit_reports_last_log_line() {
        let dir = TestDir::new("unexpected-exit");
        let log_path = dir.path().join("clipaz-ffmpeg-test.log");
        let (program, args) = stderr_and_exit_command(
            &[
                "first diagnostic line",
                "ddagrab: output index 9 not found",
                "",
            ],
            1,
        );

        let mut backend =
            WindowsCapture::spawn_with_log(OsStr::new(program), &args, log_path.clone())
                .expect("spawn test child");

        let mut buf = [0u8; 64];
        let err = backend.read_chunk(&mut buf).unwrap_err();
        match err {
            ClipazError::CaptureStart(msg) => {
                assert_eq!(msg, "ddagrab: output index 9 not found");
            }
            other => panic!("expected ClipazError::CaptureStart, got {other:?}"),
        }

        // Subsequent reads after EOF return Ok(0).
        assert_eq!(backend.read_chunk(&mut buf).unwrap(), 0);

        drop(backend);
        assert!(
            !log_path.exists(),
            "log file must be deleted when WindowsCapture is dropped"
        );
    }

    #[test]
    fn unexpected_zero_exit_also_reports_last_log_line() {
        let dir = TestDir::new("unexpected-zero-exit");
        let log_path = dir.path().join("clipaz-ffmpeg-zero.log");
        let (program, args) = stderr_and_exit_command(&["desktop switched during capture"], 0);

        let mut backend =
            WindowsCapture::spawn_with_log(OsStr::new(program), &args, log_path.clone())
                .expect("spawn test child");

        let mut buf = [0u8; 64];
        let err = backend.read_chunk(&mut buf).unwrap_err();
        assert!(
            matches!(err, ClipazError::CaptureStart(ref msg) if msg == "desktop switched during capture"),
            "expected CaptureStart with last log line, got {err:?}"
        );

        drop(backend);
        assert!(!log_path.exists());
    }

    #[test]
    fn unexpected_exit_with_empty_log_returns_capture_start_error() {
        let dir = TestDir::new("empty-log");
        let log_path = dir.path().join("clipaz-ffmpeg-empty.log");
        let (program, args) = exit_command(2);

        let mut backend =
            WindowsCapture::spawn_with_log(OsStr::new(program), &args, log_path.clone())
                .expect("spawn test child");

        let mut buf = [0u8; 64];
        let err = backend.read_chunk(&mut buf).unwrap_err();
        assert!(
            matches!(err, ClipazError::CaptureStart(ref msg) if !msg.is_empty()),
            "expected CaptureStart fallback message, got {err:?}"
        );

        drop(backend);
        assert!(!log_path.exists());
    }

    #[test]
    fn read_last_log_line_handles_large_log_files() {
        let dir = TestDir::new("large-log");
        let log_path = dir.path().join("large.log");
        let mut contents = "repeated warning line\n".repeat(4_000);
        contents.push_str("final tail error message\r\n\r\n");
        fs::write(&log_path, contents).expect("write large log");

        assert_eq!(
            read_last_log_line(&log_path).as_deref(),
            Some("final tail error message")
        );
    }

    #[test]
    fn default_log_path_is_scoped_by_pid_in_temp_dir() {
        let path = default_log_path();
        assert_eq!(path.parent(), Some(std::env::temp_dir().as_path()));
        assert_eq!(
            path.file_name().and_then(OsStr::to_str),
            Some(format!("clipaz-ffmpeg-{}.log", std::process::id()).as_str())
        );
    }

    #[test]
    fn windows_capture_start_rejects_invalid_config() {
        let invalid = Config {
            fps: 0,
            ..sample_config()
        };

        let err = WindowsCapture::start(OsStr::new("ffmpeg"), &invalid, 0).unwrap_err();
        assert!(
            matches!(err, ClipazError::InvalidConfig(_)),
            "expected InvalidConfig, got {err:?}"
        );
    }

    #[test]
    fn windows_capture_start_uses_given_program_path() {
        let sentinel = "clipaz-sentinel-ffmpeg-path-slice12-nonexistent";
        let err = WindowsCapture::start(OsStr::new(sentinel), &sample_config(), 0).unwrap_err();

        match err {
            ClipazError::CaptureStart(msg) => {
                assert!(
                    msg.contains(sentinel),
                    "error must contain the exact program path passed to start: {msg}"
                );
                assert!(
                    msg.contains("ffmpeg.exe") && msg.contains("clipaz.exe"),
                    "error must retain guidance for missing ffmpeg.exe: {msg}"
                );
            }
            other => panic!("expected ClipazError::CaptureStart, got {other:?}"),
        }
    }

    #[test]
    fn windows_capture_missing_binary_mentions_ffmpeg_next_to_clipaz() {
        let dir = TestDir::new("missing-bin");
        let log_path = dir.path().join("clipaz-ffmpeg-missing.log");

        let err = WindowsCapture::start_inner(
            OsStr::new("clipaz-nonexistent-ffmpeg-binary"),
            &sample_config(),
            0,
            log_path.clone(),
            None,
        )
        .unwrap_err();

        match err {
            ClipazError::CaptureStart(msg) => {
                assert!(
                    msg.contains("ffmpeg.exe") && msg.contains("clipaz.exe"),
                    "error must instruct placing ffmpeg.exe next to clipaz.exe: {msg}"
                );
            }
            other => panic!("expected ClipazError::CaptureStart, got {other:?}"),
        }
        assert!(
            !log_path.exists(),
            "failed start must not leave a log file behind"
        );
    }

    #[test]
    fn spawn_with_log_missing_binary_cleans_up_log_file_and_mentions_ffmpeg() {
        let dir = TestDir::new("spawn-missing-bin");
        let log_path = dir.path().join("clipaz-ffmpeg-spawn-missing.log");
        let missing = "clipaz-nonexistent-ffmpeg-binary";

        let err =
            WindowsCapture::spawn_with_log(OsStr::new(missing), &[], log_path.clone()).unwrap_err();

        match err {
            ClipazError::CaptureStart(msg) => {
                assert!(
                    msg.contains(missing),
                    "spawn failure must include the program path: {msg}"
                );
                assert!(
                    msg.contains("ffmpeg.exe") && msg.contains("clipaz.exe"),
                    "spawn failure must instruct placing ffmpeg.exe next to clipaz.exe: {msg}"
                );
            }
            other => panic!("expected ClipazError::CaptureStart, got {other:?}"),
        }
        assert!(
            !log_path.exists(),
            "spawn failure must remove the created log file"
        );
    }

    #[test]
    fn resolve_encoder_caches_result_and_does_not_cache_missing_binary() {
        let cache = OnceLock::new();

        // Missing binary returns CaptureStart without populating the cache.
        let err = resolve_encoder(OsStr::new("clipaz-nonexistent-ffmpeg-binary"), Some(&cache))
            .unwrap_err();
        assert!(matches!(err, ClipazError::CaptureStart(_)));
        assert!(cache.get().is_none(), "spawn error must not populate cache");

        // Pre-populated cache is returned directly without invoking the binary.
        let _ = cache.set("h264_qsv");
        let cached = resolve_encoder(OsStr::new("clipaz-nonexistent-ffmpeg-binary"), Some(&cache))
            .expect("cached encoder should bypass probing");
        assert_eq!(cached, "h264_qsv");
    }

    #[test]
    fn windows_capture_drop_kills_running_child_and_deletes_log() {
        let dir = TestDir::new("drop-cleanup");
        let log_path = dir.path().join("clipaz-ffmpeg-drop.log");
        let (program, args) = sleep_command();

        let backend = WindowsCapture::spawn_with_log(OsStr::new(program), &args, log_path.clone())
            .expect("spawn sleeping child");
        assert!(log_path.exists(), "log file should exist while capturing");

        drop(backend);
        assert!(
            !log_path.exists(),
            "log file must be deleted on Drop after child is killed and reaped"
        );
    }

    #[test]
    fn windows_capture_stop_handle_unblocks_read_chunk_cleanly() {
        use std::sync::mpsc;
        use std::thread;

        let dir = TestDir::new("stop-handle");
        let log_path = dir.path().join("clipaz-ffmpeg-stop.log");
        #[cfg(unix)]
        let (program, args) = (
            "/bin/sh",
            vec!["-c".to_string(), "printf 'R'; exec sleep 60".to_string()],
        );
        #[cfg(windows)]
        let (program, args) = sleep_command();

        let mut backend =
            WindowsCapture::spawn_with_log(OsStr::new(program), &args, log_path.clone())
                .expect("spawn child");
        let stop_handle = backend
            .stop_handle()
            .expect("WindowsCapture must provide stop_handle");

        let mut empty = [];
        assert_eq!(backend.read_chunk(&mut empty).unwrap(), 0);

        let mut ready = [0u8; 1];
        assert_eq!(backend.read_chunk(&mut ready).unwrap(), 1);

        let (entered_tx, entered_rx) = mpsc::channel();
        let reader = thread::spawn(move || {
            let _ = entered_tx.send(());
            let mut buf = [0u8; 64];
            let res = loop {
                match backend.read_chunk(&mut buf) {
                    Ok(0) => break Ok(0),
                    Ok(_) => continue,
                    Err(err) => break Err(err),
                }
            };
            drop(backend);
            res
        });

        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("reader thread should enter read_chunk");

        stop_handle();
        stop_handle();

        let result = reader.join().expect("reader thread should not panic");
        assert_eq!(
            result.expect("stopped read_chunk should return Ok(0), not an error"),
            0
        );
        assert!(!log_path.exists(), "log file should be removed after drop");
    }

    #[test]
    fn windows_capture_is_send() {
        fn assert_send<T: CaptureBackend + Send + fmt::Debug>() {}
        assert_send::<WindowsCapture>();
    }
}
