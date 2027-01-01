use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::error::ClipazError;

/// Maximum stderr bytes retained in memory from a single `ffmpeg` invocation.
const MAX_STDERR_BYTES: usize = 64 * 1024;

/// Tracks the last allocated clip timestamp (milliseconds since Unix epoch) to guarantee
/// monotonic, collision-free filenames across concurrent or same-millisecond saves.
static LAST_CLIP_TIMESTAMP_MS: AtomicU64 = AtomicU64::new(0);

/// Metadata describing a successfully saved clip file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipMetadata {
    /// Final path to the saved `.mp4` file on disk.
    pub path: PathBuf,
    /// Size of the final saved `.mp4` file in bytes.
    pub bytes_written: u64,
}

/// Persists buffered MPEG-TS bytes into a saved clip artifact.
pub trait ClipSaver: Send + Sync {
    /// Saves `mpegts_bytes` into `output_dir` and returns metadata for the saved clip.
    ///
    /// # Errors
    /// Returns [`ClipazError::EmptyBuffer`] if `mpegts_bytes` is empty,
    /// [`ClipazError::SaveFailed`] if remuxing exits unsuccessfully, or
    /// [`ClipazError::Io`] on filesystem or process I/O failure.
    fn save(&self, mpegts_bytes: &[u8], output_dir: &Path) -> Result<ClipMetadata, ClipazError>;
}

/// Captured exit status and stderr output from running the remux command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommandOutput {
    /// Process exit code (`Some(0)` indicates success; `None` indicates signal termination).
    pub(crate) exit_code: Option<i32>,
    /// Captured UTF-8 (lossy) stderr output (bounded to [`MAX_STDERR_BYTES`]).
    pub(crate) stderr: String,
}

impl CommandOutput {
    pub(crate) fn is_success(&self) -> bool {
        self.exit_code == Some(0)
    }
}

/// Abstraction over spawning and piping stdin to the external `ffmpeg` binary.
pub(crate) trait CommandRunner: Send + Sync {
    /// Executes `program` with `args`, streaming `stdin_bytes` to its stdin and returning output.
    ///
    /// # Errors
    /// Returns [`io::Error`] if spawning the process or reading/writing pipes fails.
    fn run(
        &self,
        program: &OsStr,
        args: &[OsString],
        stdin_bytes: &[u8],
    ) -> Result<CommandOutput, io::Error>;
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn take_stdin(&mut self) -> Result<std::process::ChildStdin, io::Error> {
        self.0
            .as_mut()
            .and_then(|child| child.stdin.take())
            .ok_or_else(|| io::Error::other("child stdin pipe unavailable"))
    }

    fn take_stderr(&mut self) -> Result<std::process::ChildStderr, io::Error> {
        self.0
            .as_mut()
            .and_then(|child| child.stderr.take())
            .ok_or_else(|| io::Error::other("child stderr pipe unavailable"))
    }

    fn wait(mut self) -> Result<ExitStatus, io::Error> {
        let Some(child) = self.0.as_mut() else {
            return Err(io::Error::other("child process already reaped"));
        };
        let status = child.wait()?;
        // Disarm Drop only after the child has been successfully reaped.
        self.0 = None;
        Ok(status)
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct TempFileGuard<'a> {
    path: &'a Path,
    active: bool,
}

impl<'a> TempFileGuard<'a> {
    fn new(path: &'a Path) -> Self {
        Self { path, active: true }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for TempFileGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = fs::remove_file(self.path);
        }
    }
}

struct ProcessCommandRunner;

impl CommandRunner for ProcessCommandRunner {
    fn run(
        &self,
        program: &OsStr,
        args: &[OsString],
        stdin_bytes: &[u8],
    ) -> Result<CommandOutput, io::Error> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        // Place the save child in its own process group so terminal Ctrl+C (SIGINT)
        // is delivered only to `clipaz`, allowing an in-progress save to finish cleanly.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        crate::hide_console_window(&mut cmd);
        let child = cmd.spawn()?;

        let mut guard = ChildGuard::new(child);
        let mut stdin = guard.take_stdin()?;
        let mut stderr = guard.take_stderr()?;

        // Drain stderr concurrently with writing stdin so neither OS pipe buffer can deadlock.
        // Retain at most MAX_STDERR_BYTES in memory while still draining the pipe to EOF.
        let (write_result, stderr_result) = thread::scope(|scope| {
            let stderr_handle = scope.spawn(move || {
                let mut buf = Vec::new();
                stderr
                    .by_ref()
                    .take(MAX_STDERR_BYTES as u64)
                    .read_to_end(&mut buf)?;
                io::copy(&mut stderr, &mut io::sink())?;
                Ok::<Vec<u8>, io::Error>(buf)
            });

            let write_result = stdin.write_all(stdin_bytes);
            drop(stdin);

            let stderr_result = match stderr_handle.join() {
                Ok(res) => res,
                Err(_) => Err(io::Error::other("stderr reader thread panicked")),
            };

            (write_result, stderr_result)
        });

        // Propagate non-BrokenPipe write failures immediately; for BrokenPipe, still collect
        // stderr and exit status so callers get the real ffmpeg error if it exited early.
        let broken_pipe_err = match write_result {
            Ok(()) => None,
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Some(err),
            Err(err) => return Err(err),
        };

        let stderr_bytes = stderr_result?;
        let status = guard.wait()?;

        if status.success()
            && let Some(err) = broken_pipe_err
        {
            return Err(err);
        }

        Ok(CommandOutput {
            exit_code: status.code(),
            stderr: String::from_utf8_lossy(&stderr_bytes).into_owned(),
        })
    }
}

/// Remuxes buffered MPEG-TS bytes to an atomic `.mp4` clip using `ffmpeg -c copy`.
pub struct FfmpegSaver {
    program: OsString,
    runner: Box<dyn CommandRunner>,
}

impl fmt::Debug for FfmpegSaver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FfmpegSaver")
            .field("program", &self.program)
            .finish_non_exhaustive()
    }
}

impl FfmpegSaver {
    /// Creates an [`FfmpegSaver`] invoking `ffmpeg` from `PATH`.
    pub fn new() -> Self {
        Self::with_binary("ffmpeg")
    }

    /// Creates an [`FfmpegSaver`] invoking a custom `ffmpeg` executable path or name.
    pub fn with_binary(program: impl Into<OsString>) -> Self {
        Self::with_runner(program, ProcessCommandRunner)
    }

    /// Creates an [`FfmpegSaver`] backed by a custom [`CommandRunner`] (useful for testing).
    pub(crate) fn with_runner(
        program: impl Into<OsString>,
        runner: impl CommandRunner + 'static,
    ) -> Self {
        Self {
            program: program.into(),
            runner: Box::new(runner),
        }
    }
}

impl Default for FfmpegSaver {
    fn default() -> Self {
        Self::new()
    }
}

impl ClipSaver for FfmpegSaver {
    fn save(&self, mpegts_bytes: &[u8], output_dir: &Path) -> Result<ClipMetadata, ClipazError> {
        if mpegts_bytes.is_empty() {
            return Err(ClipazError::EmptyBuffer);
        }
        if output_dir.as_os_str().is_empty() {
            return Err(ClipazError::InvalidConfig(
                "output_dir must not be empty".to_string(),
            ));
        }

        fs::create_dir_all(output_dir)?;

        let (tmp_path, final_path) = allocate_clip_paths(output_dir);
        let mut tmp_guard = TempFileGuard::new(&tmp_path);
        let args = build_ffmpeg_args(&tmp_path);
        let output = self.runner.run(&self.program, &args, mpegts_bytes)?;

        if !output.is_success() {
            return Err(ClipazError::SaveFailed {
                exit_code: output.exit_code,
                stderr: output.stderr,
            });
        }

        // Read metadata before renaming so `fs::rename` is the final atomic commit point.
        let bytes_written = fs::metadata(&tmp_path)?.len();
        fs::rename(&tmp_path, &final_path)?;
        tmp_guard.disarm();

        Ok(ClipMetadata {
            path: final_path,
            bytes_written,
        })
    }
}

/// Allocates strictly monotonic UTC timestamps (at millisecond resolution) to avoid
/// filename collisions across concurrent or rapid sequential saves.
fn next_unique_timestamp() -> SystemTime {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis()
        .min(u128::from(u64::MAX)) as u64;

    let mut current = LAST_CLIP_TIMESTAMP_MS.load(Ordering::Relaxed);
    loop {
        let next = if now_ms > current {
            now_ms
        } else {
            current.saturating_add(1)
        };
        match LAST_CLIP_TIMESTAMP_MS.compare_exchange_weak(
            current,
            next,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => return UNIX_EPOCH + Duration::from_millis(next),
            Err(actual) => current = actual,
        }
    }
}

/// Derives non-colliding `(tmp_path, final_path)` pairs inside `output_dir`.
fn allocate_clip_paths(output_dir: &Path) -> (PathBuf, PathBuf) {
    loop {
        let final_filename = format_clip_filename(next_unique_timestamp());
        let stem = final_filename
            .strip_suffix(".mp4")
            .unwrap_or(&final_filename);
        let tmp_filename = format!(".{stem}.tmp.mp4");
        let tmp_path = output_dir.join(&tmp_filename);
        let final_path = output_dir.join(&final_filename);

        if !tmp_path.exists() && !final_path.exists() {
            return (tmp_path, final_path);
        }
    }
}

/// Formats a UTC timestamp into a sortable clip filename: `clip_<YYYYMMDD_HHMMSS_mmm>.mp4`.
///
/// Timestamps earlier than the Unix epoch saturate to `19700101_000000_000`.
pub fn format_clip_filename(timestamp: SystemTime) -> String {
    let duration = timestamp
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO);
    let total_secs = duration.as_secs();
    let millis = duration.subsec_millis();

    let days_since_epoch = i128::from(total_secs / 86_400);
    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    let (year, month, day) = civil_from_days(days_since_epoch);
    format!("clip_{year:04}{month:02}{day:02}_{hour:02}{minute:02}{second:02}_{millis:03}.mp4")
}

/// Converts days since 1970-01-01 (UTC) to `(year, month, day)` in the proleptic Gregorian calendar.
///
/// Uses Howard Hinnant's civil-from-days algorithm.
fn civil_from_days(days_since_epoch: i128) -> (i128, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

/// Builds the `ffmpeg` argument list for remuxing MPEG-TS from stdin into `tmp_path`.
pub fn build_ffmpeg_args(tmp_path: &Path) -> Vec<OsString> {
    vec![
        OsString::from("-hide_banner"),
        OsString::from("-loglevel"),
        OsString::from("error"),
        OsString::from("-fflags"),
        OsString::from("+discardcorrupt"),
        OsString::from("-f"),
        OsString::from("mpegts"),
        OsString::from("-i"),
        OsString::from("pipe:0"),
        OsString::from("-c"),
        OsString::from("copy"),
        OsString::from("-movflags"),
        OsString::from("+faststart"),
        tmp_path.as_os_str().to_os_string(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, UNIX_EPOCH};

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let id = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "clipaz-saver-test-{}-{}-{}",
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

    #[derive(Debug, Clone)]
    struct RecordedInvocation {
        program: OsString,
        args: Vec<OsString>,
        stdin_bytes: Vec<u8>,
    }

    type RunnerAction =
        Box<dyn Fn(&OsStr, &[OsString], &[u8]) -> Result<CommandOutput, io::Error> + Send + Sync>;

    struct StubRunner {
        calls: Arc<AtomicUsize>,
        invocations: Arc<Mutex<Vec<RecordedInvocation>>>,
        action: RunnerAction,
    }

    impl StubRunner {
        fn new(
            action: impl Fn(&OsStr, &[OsString], &[u8]) -> Result<CommandOutput, io::Error>
            + Send
            + Sync
            + 'static,
        ) -> (Self, Arc<AtomicUsize>, Arc<Mutex<Vec<RecordedInvocation>>>) {
            let calls = Arc::new(AtomicUsize::new(0));
            let invocations = Arc::new(Mutex::new(Vec::new()));
            let runner = Self {
                calls: Arc::clone(&calls),
                invocations: Arc::clone(&invocations),
                action: Box::new(action),
            };
            (runner, calls, invocations)
        }
    }

    impl CommandRunner for StubRunner {
        fn run(
            &self,
            program: &OsStr,
            args: &[OsString],
            stdin_bytes: &[u8],
        ) -> Result<CommandOutput, io::Error> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.invocations
                .lock()
                .expect("lock invocations")
                .push(RecordedInvocation {
                    program: program.to_os_string(),
                    args: args.to_vec(),
                    stdin_bytes: stdin_bytes.to_vec(),
                });
            (self.action)(program, args, stdin_bytes)
        }
    }

    fn is_valid_clip_filename(name: &str) -> bool {
        // Expected exact shape: clip_YYYYMMDD_HHMMSS_mmm.mp4 (28 ASCII chars)
        let Some(rest) = name.strip_prefix("clip_") else {
            return false;
        };
        let Some(stamp) = rest.strip_suffix(".mp4") else {
            return false;
        };
        let parts: Vec<&str> = stamp.split('_').collect();
        parts.len() == 3
            && parts[0].len() == 8
            && parts[0].bytes().all(|b| b.is_ascii_digit())
            && parts[1].len() == 6
            && parts[1].bytes().all(|b| b.is_ascii_digit())
            && parts[2].len() == 3
            && parts[2].bytes().all(|b| b.is_ascii_digit())
    }

    #[test]
    fn save_rejects_empty_bytes_without_creating_files() {
        let root = TestDir::new("empty");
        let output_dir = root.path().join("must-not-be-created");
        let (runner, calls, _) = StubRunner::new(|_, _, _| {
            panic!("runner must not be invoked for empty input");
        });
        let saver = FfmpegSaver::with_runner("ffmpeg", runner);

        let err = saver.save(&[], &output_dir).unwrap_err();

        assert!(
            matches!(err, ClipazError::EmptyBuffer),
            "expected EmptyBuffer, got {err:?}"
        );
        assert!(
            !output_dir.exists(),
            "output_dir should not be created when input is empty"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn save_creates_missing_output_directory() {
        let root = TestDir::new("create-dir");
        let output_dir = root.path().join("nested").join("clips");
        assert!(!output_dir.exists());

        let remuxed = b"ftypisom-mock-mp4-data";
        let (runner, calls, _) = StubRunner::new(move |_, args, _| {
            let tmp_path = PathBuf::from(args.last().expect("tmp output arg"));
            assert!(
                tmp_path.parent().expect("tmp parent").is_dir(),
                "output_dir must exist before spawning ffmpeg"
            );
            fs::write(&tmp_path, remuxed)?;
            Ok(CommandOutput {
                exit_code: Some(0),
                stderr: String::new(),
            })
        });
        let saver = FfmpegSaver::with_runner("ffmpeg", runner);

        let metadata = saver.save(b"mpegts-payload", &output_dir).unwrap();

        assert!(output_dir.is_dir());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(metadata.path.parent(), Some(output_dir.as_path()));
        assert!(metadata.path.is_file());
        assert_eq!(metadata.bytes_written, remuxed.len() as u64);
    }

    #[test]
    fn filename_format_is_valid_and_sortable() {
        let epoch = UNIX_EPOCH;
        let y2k_leap = UNIX_EPOCH + Duration::from_secs(951_825_600);
        let leap_day = UNIX_EPOCH + Duration::from_secs(1_709_251_199) + Duration::from_millis(999);
        let t1 = UNIX_EPOCH + Duration::from_secs(1_798_520_767) + Duration::from_millis(8);
        let t2 = UNIX_EPOCH + Duration::from_secs(1_798_520_767) + Duration::from_millis(120);
        let t3 = UNIX_EPOCH + Duration::from_secs(1_798_520_768) + Duration::from_millis(0);

        let name_epoch = format_clip_filename(epoch);
        let name_y2k = format_clip_filename(y2k_leap);
        let name_leap = format_clip_filename(leap_day);
        let name_t1 = format_clip_filename(t1);
        let name_t2 = format_clip_filename(t2);
        let name_t3 = format_clip_filename(t3);

        assert_eq!(name_epoch, "clip_19700101_000000_000.mp4");
        assert_eq!(name_y2k, "clip_20000229_120000_000.mp4");
        assert_eq!(name_leap, "clip_20240229_235959_999.mp4");
        assert_eq!(name_t1, "clip_20261229_050607_008.mp4");
        assert_eq!(name_t2, "clip_20261229_050607_120.mp4");
        assert_eq!(name_t3, "clip_20261229_050608_000.mp4");

        for name in [
            &name_epoch,
            &name_y2k,
            &name_leap,
            &name_t1,
            &name_t2,
            &name_t3,
        ] {
            assert!(is_valid_clip_filename(name), "invalid filename: {name}");
        }

        assert!(name_epoch < name_y2k);
        assert!(name_y2k < name_leap);
        assert!(name_leap < name_t1);
        assert!(name_t1 < name_t2);
        assert!(name_t2 < name_t3);

        // Pre-epoch timestamps saturate cleanly without panicking.
        let pre_epoch = UNIX_EPOCH
            .checked_sub(Duration::from_secs(10))
            .unwrap_or(UNIX_EPOCH);
        assert_eq!(
            format_clip_filename(pre_epoch),
            "clip_19700101_000000_000.mp4"
        );
    }

    #[test]
    fn ffmpeg_args_include_mpegts_stdin_and_stream_copy() {
        let tmp_path = Path::new("/tmp/clips/.clip_20261229_050607_008.tmp.mp4");
        let args = build_ffmpeg_args(tmp_path);

        let expected: Vec<OsString> = [
            "-hide_banner",
            "-loglevel",
            "error",
            "-fflags",
            "+discardcorrupt",
            "-f",
            "mpegts",
            "-i",
            "pipe:0",
            "-c",
            "copy",
            "-movflags",
            "+faststart",
            "/tmp/clips/.clip_20261229_050607_008.tmp.mp4",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();

        assert_eq!(args, expected);
    }

    #[test]
    fn successful_remux_renames_temp_file_to_final_mp4() {
        let root = TestDir::new("success-rename");
        let output_dir = root.path();
        let input_ts = b"sync-byte-0x47-mpegts-stream-bytes";
        let remuxed_mp4 = b"\x00\x00\x00\x18ftypmp42remuxed-output";
        let observed_tmp_path: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
        let observed_tmp_clone = Arc::clone(&observed_tmp_path);

        let (runner, calls, invocations) = StubRunner::new(move |_, args, _| {
            let tmp_path = PathBuf::from(args.last().expect("tmp output path argument"));
            *observed_tmp_clone.lock().expect("lock tmp path") = Some(tmp_path.clone());
            fs::write(&tmp_path, remuxed_mp4)?;
            Ok(CommandOutput {
                exit_code: Some(0),
                stderr: String::new(),
            })
        });
        let saver = FfmpegSaver::with_runner("ffmpeg", runner);

        let metadata = saver.save(input_ts, output_dir).unwrap();

        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let recorded = invocations.lock().expect("lock invocations");
        assert_eq!(recorded[0].program, OsStr::new("ffmpeg"));
        assert_eq!(recorded[0].stdin_bytes, input_ts);

        let tmp_path = observed_tmp_path
            .lock()
            .expect("lock tmp path")
            .clone()
            .expect("runner should have received a tmp path");
        let tmp_name = tmp_path
            .file_name()
            .expect("tmp filename")
            .to_str()
            .expect("utf8 tmp filename");
        assert!(
            tmp_name.starts_with(".clip_") && tmp_name.ends_with(".tmp.mp4"),
            "unexpected temp filename: {tmp_name}"
        );
        assert_eq!(recorded[0].args, build_ffmpeg_args(&tmp_path));

        // Temp file must have been atomically renamed to the final .mp4 path.
        assert!(!tmp_path.exists(), "temp file must not remain after rename");
        assert!(metadata.path.is_file(), "final .mp4 file must exist");
        let final_name = metadata
            .path
            .file_name()
            .expect("final filename")
            .to_str()
            .expect("utf8 final filename");
        assert!(
            is_valid_clip_filename(final_name),
            "unexpected final filename: {final_name}"
        );
        assert_eq!(
            tmp_name,
            format!(
                ".{}.tmp.mp4",
                final_name.strip_suffix(".mp4").expect(".mp4 suffix")
            ),
            "temp filename must correspond to final filename"
        );
        assert_eq!(fs::read(&metadata.path).unwrap(), remuxed_mp4);
        assert_eq!(metadata.bytes_written, remuxed_mp4.len() as u64);

        let entries: Vec<PathBuf> = fs::read_dir(output_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(entries, vec![metadata.path]);
    }

    #[test]
    fn failed_remux_returns_save_failed_and_deletes_temp_file() {
        let root = TestDir::new("failed-remux");
        let output_dir = root.path();
        let observed_tmp_path: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
        let observed_tmp_clone = Arc::clone(&observed_tmp_path);

        let (runner, _, _) = StubRunner::new(move |_, args, _| {
            let tmp_path = PathBuf::from(args.last().expect("tmp output path argument"));
            *observed_tmp_clone.lock().expect("lock tmp path") = Some(tmp_path.clone());
            // Simulate ffmpeg creating a partial output file before failing.
            fs::write(&tmp_path, b"partial-corrupt-mp4")?;
            Ok(CommandOutput {
                exit_code: Some(1),
                stderr: "Invalid data found when processing input\n".to_string(),
            })
        });
        let saver = FfmpegSaver::with_runner("ffmpeg", runner);

        let err = saver.save(b"corrupt-mpegts", output_dir).unwrap_err();

        match err {
            ClipazError::SaveFailed { exit_code, stderr } => {
                assert_eq!(exit_code, Some(1));
                assert!(
                    stderr.contains("Invalid data found when processing input"),
                    "unexpected stderr: {stderr}"
                );
            }
            other => panic!("expected ClipazError::SaveFailed, got {other:?}"),
        }

        let tmp_path = observed_tmp_path
            .lock()
            .expect("lock tmp path")
            .clone()
            .expect("tmp path recorded");
        assert!(
            !tmp_path.exists(),
            "temp file must be deleted on remux failure"
        );
        let remaining: Vec<_> = fs::read_dir(output_dir).unwrap().collect();
        assert!(
            remaining.is_empty(),
            "no partial or final files may remain after failure: {remaining:?}"
        );
    }

    #[test]
    fn runner_io_error_deletes_temp_file_and_returns_io_error() {
        let root = TestDir::new("runner-io-error");
        let output_dir = root.path();

        let (runner, _, _) = StubRunner::new(|_, args, _| {
            let tmp_path = PathBuf::from(args.last().expect("tmp output path argument"));
            fs::write(&tmp_path, b"partial-before-io-failure")?;
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe broken"))
        });
        let saver = FfmpegSaver::with_runner("ffmpeg", runner);

        let err = saver.save(b"mpegts-data", output_dir).unwrap_err();

        match err {
            ClipazError::Io(io_err) => {
                assert_eq!(io_err.kind(), io::ErrorKind::BrokenPipe);
            }
            other => panic!("expected ClipazError::Io, got {other:?}"),
        }

        let remaining: Vec<_> = fs::read_dir(output_dir).unwrap().collect();
        assert!(
            remaining.is_empty(),
            "temp file must be deleted when runner returns io::Error: {remaining:?}"
        );
    }

    #[test]
    fn missing_binary_returns_error_and_leaves_no_partial_file() {
        let root = TestDir::new("missing-binary");
        let output_dir = root.path();
        let saver = FfmpegSaver::with_binary("clipaz-nonexistent-ffmpeg-binary-for-test");

        let err = saver.save(b"mpegts-payload", output_dir).unwrap_err();

        match err {
            ClipazError::Io(io_err) => {
                assert_eq!(io_err.kind(), io::ErrorKind::NotFound);
            }
            other => panic!("expected ClipazError::Io(NotFound), got {other:?}"),
        }

        let remaining: Vec<_> = fs::read_dir(output_dir).unwrap().collect();
        assert!(
            remaining.is_empty(),
            "no partial file may remain after spawn failure: {remaining:?}"
        );
    }

    #[test]
    fn ffmpeg_saver_implements_clip_saver_send_sync() {
        fn assert_clip_saver_bounds<T: ClipSaver + Send + Sync + fmt::Debug>() {}
        assert_clip_saver_bounds::<FfmpegSaver>();
        let saver = FfmpegSaver::default();
        assert!(format!("{saver:?}").contains("ffmpeg"));
        let _trait_obj: Box<dyn ClipSaver> = Box::new(saver);
    }

    #[test]
    fn ffmpeg_saver_with_binary_preserves_explicit_path() {
        let custom_path = PathBuf::from("custom-clipaz-bundle")
            .join("bin")
            .join("ffmpeg-bundled");
        let saver = FfmpegSaver::with_binary(&custom_path);
        assert_eq!(saver.program, custom_path.as_os_str());

        let root = TestDir::new("explicit-binary-path");
        let output_dir = root.path();
        let expected = custom_path.clone();
        let (runner, calls, _) = StubRunner::new(move |program, args, _| {
            assert_eq!(program, expected.as_os_str());
            let tmp_path = PathBuf::from(args.last().expect("tmp output arg"));
            fs::write(&tmp_path, b"ftypisom-mock-mp4")?;
            Ok(CommandOutput {
                exit_code: Some(0),
                stderr: String::new(),
            })
        });
        let runner_saver = FfmpegSaver::with_runner(&custom_path, runner);
        let metadata = runner_saver.save(b"mpegts-payload", output_dir).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(metadata.path.is_file());
    }

    #[test]
    fn save_rejects_empty_output_dir() {
        let (runner, calls, _) = StubRunner::new(|_, _, _| {
            panic!("runner must not be invoked when output_dir is empty");
        });
        let saver = FfmpegSaver::with_runner("ffmpeg", runner);

        let err = saver.save(b"mpegts-payload", Path::new("")).unwrap_err();

        assert!(
            matches!(err, ClipazError::InvalidConfig(_)),
            "expected InvalidConfig for empty output_dir, got {err:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn save_handles_signal_termination_and_deletes_temp_file() {
        let root = TestDir::new("signal-terminated");
        let output_dir = root.path();

        let (runner, _, _) = StubRunner::new(|_, args, _| {
            let tmp_path = PathBuf::from(args.last().expect("tmp output path argument"));
            fs::write(&tmp_path, b"partial-before-signal")?;
            Ok(CommandOutput {
                exit_code: None,
                stderr: "terminated".to_string(),
            })
        });
        let saver = FfmpegSaver::with_runner("ffmpeg", runner);

        let err = saver.save(b"mpegts-payload", output_dir).unwrap_err();

        match err {
            ClipazError::SaveFailed { exit_code, stderr } => {
                assert_eq!(exit_code, None);
                assert_eq!(stderr, "terminated");
            }
            other => panic!("expected SaveFailed with None exit_code, got {other:?}"),
        }

        let remaining: Vec<_> = fs::read_dir(output_dir).unwrap().collect();
        assert!(remaining.is_empty(), "temp file must be deleted");
    }

    #[test]
    fn save_cleans_up_temp_file_when_rename_fails() {
        let root = TestDir::new("rename-fails");
        let output_dir = root.path();

        // Runner writes a directory at the final path (so rename of file -> non-empty dir fails),
        // then creates the temp file and reports exit 0.
        let (runner, _, _) = StubRunner::new(|_, args, _| {
            let tmp_path = PathBuf::from(args.last().expect("tmp output path argument"));
            let tmp_name = tmp_path
                .file_name()
                .expect("tmp filename")
                .to_str()
                .expect("utf8");
            let stem = tmp_name
                .strip_prefix('.')
                .and_then(|s| s.strip_suffix(".tmp.mp4"))
                .expect("expected .clip_*.tmp.mp4");
            let final_path = tmp_path
                .parent()
                .expect("parent")
                .join(format!("{stem}.mp4"));
            fs::create_dir(&final_path)?;
            fs::write(final_path.join("blocker"), b"block-rename")?;
            fs::write(&tmp_path, b"remuxed-bytes")?;
            Ok(CommandOutput {
                exit_code: Some(0),
                stderr: String::new(),
            })
        });
        let saver = FfmpegSaver::with_runner("ffmpeg", runner);

        let err = saver.save(b"mpegts-payload", output_dir).unwrap_err();

        assert!(
            matches!(err, ClipazError::Io(_)),
            "expected Io error on rename failure, got {err:?}"
        );

        // No hidden temp file may remain.
        let leftover_temps: Vec<_> = fs::read_dir(output_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .filter(|name| name.to_string_lossy().ends_with(".tmp.mp4"))
            .collect();
        assert!(
            leftover_temps.is_empty(),
            "temp file must be removed on rename failure: {leftover_temps:?}"
        );
    }

    #[test]
    fn concurrent_saves_produce_distinct_files_without_collision() {
        use std::sync::Barrier;

        let root = TestDir::new("concurrent");
        let output_dir = root.path().to_path_buf();
        let (runner, _, _) = StubRunner::new(|_, args, stdin_bytes| {
            let tmp_path = PathBuf::from(args.last().expect("tmp output path argument"));
            // Fail if another concurrent save already created the exact same temp path.
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?;
            file.write_all(stdin_bytes)?;
            Ok(CommandOutput {
                exit_code: Some(0),
                stderr: String::new(),
            })
        });
        let saver = Arc::new(FfmpegSaver::with_runner("ffmpeg", runner));
        let barrier = Arc::new(Barrier::new(2));

        let mut handles = Vec::new();
        for payload in [
            b"clip-payload-one".as_slice(),
            b"clip-payload-two".as_slice(),
        ] {
            let saver = Arc::clone(&saver);
            let barrier = Arc::clone(&barrier);
            let dir = output_dir.clone();
            handles.push(thread::spawn(move || {
                barrier.wait();
                saver.save(payload, &dir)
            }));
        }

        let results: Vec<ClipMetadata> = handles
            .into_iter()
            .map(|h| h.join().expect("join thread").expect("save should succeed"))
            .collect();

        assert_ne!(
            results[0].path, results[1].path,
            "concurrent saves must produce distinct clip paths"
        );
        let mut contents: Vec<Vec<u8>> = results
            .iter()
            .map(|m| fs::read(&m.path).expect("read saved clip"))
            .collect();
        contents.sort();
        assert_eq!(
            contents,
            vec![b"clip-payload-one".to_vec(), b"clip-payload-two".to_vec()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn process_runner_streams_stdin_closes_eof_and_returns_success() {
        let root = TestDir::new("proc-success");
        let out_file = root.path().join("piped.bin");
        let payload = b"0123456789-mpegts-stream-bytes";
        let args = vec![
            OsString::from("-c"),
            OsString::from("cat > \"$1\""),
            OsString::from("sh"),
            out_file.as_os_str().to_os_string(),
        ];

        let output = ProcessCommandRunner
            .run(OsStr::new("/bin/sh"), &args, payload)
            .expect("process runner should succeed");

        assert!(output.is_success());
        assert_eq!(output.exit_code, Some(0));
        assert!(output.stderr.is_empty());
        assert_eq!(fs::read(&out_file).unwrap(), payload);
    }

    #[cfg(unix)]
    #[test]
    fn process_runner_captures_stderr_on_early_broken_pipe_failure() {
        // Large payload (> OS pipe buffer) written to a process that exits non-zero
        // without draining stdin: must surface the real stderr + exit code, not BrokenPipe.
        let large_payload = vec![0x47u8; 512 * 1024];
        let args = vec![
            OsString::from("-c"),
            OsString::from("echo 'corrupt stream header' >&2; exit 2"),
        ];

        let output = ProcessCommandRunner
            .run(OsStr::new("/bin/sh"), &args, &large_payload)
            .expect("early exit should return CommandOutput, not BrokenPipe io::Error");

        assert!(!output.is_success());
        assert_eq!(output.exit_code, Some(2));
        assert!(
            output.stderr.contains("corrupt stream header"),
            "unexpected stderr: {}",
            output.stderr
        );
    }

    #[cfg(unix)]
    #[test]
    fn process_runner_caps_excessive_stderr_without_deadlocking() {
        // Write ~200 KiB to stderr (exceeding pipe buffer and 64 KiB cap) then exit 1.
        let args = vec![
            OsString::from("-c"),
            OsString::from(
                "dd if=/dev/zero bs=1024 count=200 2>/dev/null | tr '\\0' 'E' >&2; exit 1",
            ),
        ];

        let output = ProcessCommandRunner
            .run(OsStr::new("/bin/sh"), &args, b"small-stdin")
            .expect("runner should drain stderr without deadlock");

        assert!(!output.is_success());
        assert_eq!(output.exit_code, Some(1));
        assert!(
            output.stderr.len() <= 64 * 1024,
            "stderr should be capped at 64 KiB, got {} bytes",
            output.stderr.len()
        );
        assert!(!output.stderr.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn process_runner_reports_signal_termination_with_none_exit_code() {
        let args = vec![OsString::from("-c"), OsString::from("kill -TERM $$")];

        let output = ProcessCommandRunner
            .run(OsStr::new("/bin/sh"), &args, b"")
            .expect("signal termination should return CommandOutput");

        assert!(!output.is_success());
        assert_eq!(output.exit_code, None);
    }

    #[cfg(unix)]
    #[test]
    fn process_runner_runs_child_in_isolated_process_group() {
        let args = vec![
            OsString::from("-c"),
            OsString::from("ps -o pid=,pgid= -p $$ >&2"),
        ];

        let output = ProcessCommandRunner
            .run(OsStr::new("/bin/sh"), &args, b"")
            .expect("runner should execute ps");

        assert!(output.is_success(), "stderr: {}", output.stderr);
        let nums: Vec<u32> = output
            .stderr
            .split_whitespace()
            .map(|token| token.parse::<u32>().expect("numeric pid/pgid"))
            .collect();
        assert_eq!(
            nums.len(),
            2,
            "expected `<pid> <pgid>`, got: {}",
            output.stderr
        );
        assert_eq!(
            nums[0], nums[1],
            "save child must lead its own process group so terminal Ctrl+C does not kill it"
        );
        assert_ne!(
            nums[1],
            std::process::id(),
            "save child process group must differ from parent process"
        );
    }
}
