use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

use crate::capture::linux_portal::{ScreenCastHandle, request_screen_cast};
use crate::capture::{CaptureBackend, ChildStream, StopHandle};
use crate::config::Config;
use crate::error::ClipazError;

/// File descriptor number exposed to the `gst-launch-1.0` child process for `pipewiresrc`.
pub const PIPEWIRE_CHILD_FD: i32 = 3;

/// Builds the `gst-launch-1.0` arguments for a Linux PipeWire + Intel VA-API H.264
/// MPEG-TS capture pipeline emitting stream bytes to stdout (`fdsink fd=1`).
pub fn build_linux_pipeline_args(node_id: u32, fd: i32, config: &Config) -> Vec<String> {
    vec![
        "-q".to_string(),
        "pipewiresrc".to_string(),
        format!("fd={fd}"),
        format!("path={node_id}"),
        "do-timestamp=true".to_string(),
        "!".to_string(),
        "vapostproc".to_string(),
        "!".to_string(),
        "vah264enc".to_string(),
        format!("bitrate={}", config.bitrate_kbps),
        format!("key-int-max={}", config.fps),
        "!".to_string(),
        "h264parse".to_string(),
        "config-interval=-1".to_string(),
        "!".to_string(),
        "mpegtsmux".to_string(),
        "!".to_string(),
        "fdsink".to_string(),
        "fd=1".to_string(),
    ]
}

/// Duplicates `src_fd` onto `target_fd`, retrying on `EINTR`.
///
/// # Safety
/// - `src_fd` must be a valid, currently open file descriptor.
/// - `target_fd` must be a non-negative descriptor number that is not owned by any live
///   Rust I/O handle (or this must run post-`fork`/pre-`exec` in a child process where
///   overwriting `target_fd` does not collide with `Command`'s internal error pipe).
unsafe fn dup2_retry_eintr(src_fd: RawFd, target_fd: RawFd) -> io::Result<()> {
    loop {
        // SAFETY: Preconditions on `src_fd` and `target_fd` are upheld by the caller.
        // `dup2` is async-signal-safe per POSIX.
        let rc = unsafe { libc::dup2(src_fd, target_fd) };
        if rc >= 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// Clears the `FD_CLOEXEC` flag on `fd`.
///
/// # Safety
/// - `fd` must be a valid, currently open file descriptor in this process.
unsafe fn clear_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: Caller guarantees `fd` is open. `fcntl(F_GETFD)` is async-signal-safe per POSIX.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: Caller guarantees `fd` is open and `flags & !FD_CLOEXEC` is a valid flag mask.
    // `fcntl(F_SETFD)` is async-signal-safe per POSIX.
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

/// Duplicates `src_fd` onto `target_fd` (when distinct) and ensures `FD_CLOEXEC` is
/// cleared on `target_fd` so the descriptor survives `exec`.
///
/// # Safety
/// - `src_fd` must be a valid, currently open file descriptor.
/// - When `src_fd != target_fd`, overwriting `target_fd` must not violate Rust I/O safety
///   (i.e. must only be called in a post-`fork`/pre-`exec` child where `target_fd` is free
///   for the child to inherit and does not collide with `Command`'s internal error pipe).
pub(crate) unsafe fn prepare_child_fd(src_fd: RawFd, target_fd: RawFd) -> io::Result<()> {
    if src_fd != target_fd {
        // SAFETY: Caller upholds `dup2_retry_eintr` preconditions on `src_fd` and `target_fd`.
        unsafe { dup2_retry_eintr(src_fd, target_fd)? };
    }
    // Always clear FD_CLOEXEC: POSIX `dup2(fd, fd)` is a no-op that preserves `FD_CLOEXEC`,
    // so clearing it explicitly handles both `src_fd == target_fd` and `src_fd != target_fd`.
    // SAFETY: `target_fd` is open (either identical to `src_fd` or freshly duplicated above).
    unsafe { clear_cloexec(target_fd) }
}

/// Duplicates `src_fd` to a descriptor number strictly above `PIPEWIRE_CHILD_FD` with
/// `FD_CLOEXEC` set when `src_fd` is in the stdio range (`0..=2`), preventing `Command`'s
/// stdio redirection from overwriting `src_fd` before `pre_exec` runs.
fn ensure_fd_above_stdio(src_fd: RawFd) -> io::Result<Option<OwnedFd>> {
    if src_fd > 2 {
        return Ok(None);
    }
    // SAFETY: `src_fd` is borrowed from `ScreenCastHandle`'s open `OwnedFd`; `F_DUPFD_CLOEXEC`
    // returns a fresh owned descriptor >= `PIPEWIRE_CHILD_FD + 1` or -1 on error.
    let duped = unsafe { libc::fcntl(src_fd, libc::F_DUPFD_CLOEXEC, PIPEWIRE_CHILD_FD + 1) };
    if duped < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fcntl(F_DUPFD_CLOEXEC)` succeeded and returned a newly created owned fd.
    let owned = unsafe { OwnedFd::from_raw_fd(duped) };
    Ok(Some(owned))
}

/// Linux Wayland live [`CaptureBackend`] backed by the XDG ScreenCast portal, PipeWire,
/// and `gst-launch-1.0` with Intel VA-API (`vapostproc` + `vah264enc`).
///
/// Always kills and reaps the child process and closes the portal session in [`Drop`].
pub struct LinuxCapture {
    stream: ChildStream,
    portal: Option<ScreenCastHandle>,
}

impl fmt::Debug for LinuxCapture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinuxCapture")
            .field("stopped", &self.stream.is_stopped())
            .field("has_portal", &self.portal.is_some())
            .finish_non_exhaustive()
    }
}

impl LinuxCapture {
    /// Validates `config`, opens the XDG ScreenCast portal picker, and spawns
    /// `gst-launch-1.0` reading from the granted PipeWire stream.
    ///
    /// # Errors
    /// Returns [`ClipazError::InvalidConfig`] if `config` is invalid, or
    /// [`ClipazError::CaptureStart`] if the portal request or process spawn fails.
    pub fn start(config: &Config) -> Result<Self, ClipazError> {
        config.validate()?;
        let portal = request_screen_cast()?;
        Self::start_with_handle("gst-launch-1.0", config, portal)
    }

    /// Validates `config` and spawns `program` using an existing [`ScreenCastHandle`].
    ///
    /// # Errors
    /// Returns [`ClipazError::InvalidConfig`] if `config` is invalid, or
    /// [`ClipazError::CaptureStart`] if spawning `program` fails.
    pub fn start_with_handle(
        program: impl AsRef<OsStr>,
        config: &Config,
        portal: ScreenCastHandle,
    ) -> Result<Self, ClipazError> {
        config.validate()?;
        let args = build_linux_pipeline_args(portal.node_id(), PIPEWIRE_CHILD_FD, config);
        Self::spawn_with_handle(program.as_ref(), &args, portal)
    }

    pub(crate) fn spawn_with_handle(
        program: &OsStr,
        args: &[String],
        portal: ScreenCastHandle,
    ) -> Result<Self, ClipazError> {
        let relocated_fd =
            ensure_fd_above_stdio(portal.pipewire_fd().as_raw_fd()).map_err(|err| {
                ClipazError::CaptureStart(format!(
                    "failed to duplicate PipeWire fd above stdio range: {err}"
                ))
            })?;
        let src_fd = relocated_fd
            .as_ref()
            .map_or_else(|| portal.pipewire_fd().as_raw_fd(), AsRawFd::as_raw_fd);

        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        // SAFETY: The closure runs in the forked child process right before `exec` and
        // invokes only async-signal-safe POSIX syscalls (`dup2`, `fcntl`) with no heap
        // allocation. `src_fd` is > 2 (so `Command`'s stdio setup cannot clobber it) and
        // remains open because both `portal` and `relocated_fd` stay alive until after
        // `spawn()` returns. `PIPEWIRE_CHILD_FD` (fd 3) is reserved for `pipewiresrc` per
        // spec; `Command::spawn` allocates its internal error pipe with `O_CLOEXEC`, and
        // `portal` / stdio already occupy fds 0..=3 in normal execution.
        unsafe {
            cmd.pre_exec(move || prepare_child_fd(src_fd, PIPEWIRE_CHILD_FD));
        }

        let stream = ChildStream::spawn_command(&mut cmd)?;
        drop(relocated_fd);
        Ok(Self {
            stream,
            portal: Some(portal),
        })
    }
}

impl CaptureBackend for LinuxCapture {
    fn read_chunk(&mut self, buf: &mut [u8]) -> Result<usize, ClipazError> {
        self.stream.read_chunk(buf)
    }

    fn stop(&mut self) {
        self.stream.stop();
        self.portal = None;
    }

    fn stop_handle(&self) -> Option<StopHandle> {
        Some(self.stream.stop_handle())
    }
}

impl Drop for LinuxCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::path::PathBuf;
    use std::time::Duration;

    use super::*;

    fn sample_config() -> Config {
        Config {
            buffer_duration: Duration::from_secs(30),
            max_buffer_bytes: 256 * 1024 * 1024,
            fps: 60,
            bitrate_kbps: 12_000,
            output_dir: PathBuf::from("clips"),
        }
    }

    fn create_cloexec_pipe() -> (OwnedFd, OwnedFd) {
        let (reader, writer) = std::io::pipe().expect("std::io::pipe should succeed");
        (OwnedFd::from(reader), OwnedFd::from(writer))
    }

    #[test]
    fn linux_pipeline_args_bind_pipewire_fd_and_node_id() {
        let cfg = sample_config();
        let args = build_linux_pipeline_args(77, PIPEWIRE_CHILD_FD, &cfg);

        assert_eq!(
            args,
            vec![
                "-q",
                "pipewiresrc",
                "fd=3",
                "path=77",
                "do-timestamp=true",
                "!",
                "vapostproc",
                "!",
                "vah264enc",
                "bitrate=12000",
                "key-int-max=60",
                "!",
                "h264parse",
                "config-interval=-1",
                "!",
                "mpegtsmux",
                "!",
                "fdsink",
                "fd=1",
            ]
        );

        let custom_fd_args = build_linux_pipeline_args(9001, 5, &cfg);
        assert!(custom_fd_args.contains(&"fd=5".to_string()));
        assert!(custom_fd_args.contains(&"path=9001".to_string()));
        assert!(custom_fd_args.contains(&"do-timestamp=true".to_string()));
    }

    #[test]
    fn linux_pipeline_args_include_keyframe_and_header_intervals() {
        let cfg = Config {
            fps: 30,
            bitrate_kbps: 8_500,
            ..sample_config()
        };
        let args = build_linux_pipeline_args(42, PIPEWIRE_CHILD_FD, &cfg);

        assert!(args.contains(&"vah264enc".to_string()));
        assert!(args.contains(&"bitrate=8500".to_string()));
        assert!(args.contains(&"key-int-max=30".to_string()));
        assert!(args.contains(&"h264parse".to_string()));
        assert!(args.contains(&"config-interval=-1".to_string()));
        assert!(args.contains(&"mpegtsmux".to_string()));
        assert!(args.contains(&"fdsink".to_string()));
        assert!(args.contains(&"fd=1".to_string()));
    }

    #[test]
    fn linux_capture_start_rejects_invalid_config() {
        let invalid = Config {
            fps: 0,
            ..sample_config()
        };

        let err = LinuxCapture::start(&invalid).unwrap_err();
        assert!(
            matches!(err, ClipazError::InvalidConfig(_)),
            "expected InvalidConfig before contacting portal, got {err:?}"
        );
    }

    #[test]
    fn linux_capture_missing_binary_returns_capture_start_error() {
        let (read_fd, _write_fd) = create_cloexec_pipe();
        let handle = ScreenCastHandle::from_parts(42, read_fd);

        let err = LinuxCapture::start_with_handle(
            "clipaz-nonexistent-gst-launch-binary",
            &sample_config(),
            handle,
        )
        .unwrap_err();

        assert!(
            matches!(err, ClipazError::CaptureStart(ref msg) if !msg.is_empty()),
            "expected CaptureStart error, got {err:?}"
        );
    }

    #[test]
    fn linux_capture_is_send() {
        fn assert_send<T: CaptureBackend + Send + fmt::Debug>() {}
        assert_send::<LinuxCapture>();
    }

    #[test]
    fn linux_capture_passes_cloexec_pipewire_fd_to_child_as_fd_3() {
        let (read_fd, write_fd) = create_cloexec_pipe();
        let mut writer = std::fs::File::from(write_fd);
        writer.write_all(b"pipewire-stream-bytes").unwrap();
        drop(writer);

        let handle = ScreenCastHandle::from_parts(42, read_fd);
        let args = vec!["-c".to_string(), "cat <&3".to_string()];
        let mut backend =
            LinuxCapture::spawn_with_handle(OsStr::new("/bin/sh"), &args, handle).unwrap();

        let mut received = Vec::new();
        let mut buf = [0u8; 8];
        loop {
            let n = backend.read_chunk(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            received.extend_from_slice(&buf[..n]);
        }

        assert_eq!(received, b"pipewire-stream-bytes");
    }

    #[test]
    fn prepare_child_fd_clears_cloexec_even_when_src_equals_target() {
        let (read_fd, _write_fd) = create_cloexec_pipe();
        let raw = read_fd.as_raw_fd();

        // Confirm FD_CLOEXEC starts set on the pipe2(O_CLOEXEC) descriptor.
        // SAFETY: `raw` is a valid open fd owned by `read_fd`.
        let before = unsafe { libc::fcntl(raw, libc::F_GETFD) };
        assert!(before >= 0);
        assert_ne!(before & libc::FD_CLOEXEC, 0, "FD_CLOEXEC should start set");

        // SAFETY: `raw` is a valid open fd owned by `read_fd`, and `src_fd == target_fd`
        // so `prepare_child_fd` only clears `FD_CLOEXEC` on `raw` without closing any fd.
        unsafe { prepare_child_fd(raw, raw) }.expect("prepare_child_fd(raw, raw) should succeed");

        // SAFETY: `raw` is still open and owned by `read_fd`.
        let after = unsafe { libc::fcntl(raw, libc::F_GETFD) };
        assert!(after >= 0);
        assert_eq!(
            after & libc::FD_CLOEXEC,
            0,
            "FD_CLOEXEC must be cleared even when src_fd == target_fd"
        );
    }

    #[test]
    fn linux_capture_reports_capture_stopped_on_non_zero_exit() {
        let (read_fd, _write_fd) = create_cloexec_pipe();
        let handle = ScreenCastHandle::from_parts(42, read_fd);
        let args = vec!["-c".to_string(), "exit 9".to_string()];
        let mut backend =
            LinuxCapture::spawn_with_handle(OsStr::new("/bin/sh"), &args, handle).unwrap();

        let mut buf = [0u8; 16];
        let err = backend.read_chunk(&mut buf).unwrap_err();
        assert!(
            matches!(err, ClipazError::CaptureStopped),
            "expected CaptureStopped on non-zero child exit, got {err:?}"
        );
    }

    #[test]
    fn linux_capture_drop_kills_and_reaps_running_child() {
        use std::process::Command;

        let (read_fd, write_fd) = create_cloexec_pipe();
        let mut pipe_writer = std::fs::File::from(write_fd);
        let handle = ScreenCastHandle::from_parts(42, read_fd);
        let args = vec![
            "-c".to_string(),
            "printf '%s\\n' \"$$\"; exec sleep 60".to_string(),
        ];
        let mut backend =
            LinuxCapture::spawn_with_handle(OsStr::new("/bin/sh"), &args, handle).unwrap();

        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        while !line.ends_with(b"\n") {
            let n = backend.read_chunk(&mut byte).unwrap();
            assert_eq!(n, 1, "child should emit its PID before sleeping");
            line.push(byte[0]);
        }
        let pid: u32 = std::str::from_utf8(&line)
            .unwrap()
            .trim()
            .parse()
            .expect("valid numeric PID");

        drop(backend);

        let alive = Command::new("/bin/sh")
            .args(["-c", &format!("kill -0 {pid} 2>/dev/null")])
            .status()
            .expect("invoke kill -0")
            .success();
        assert!(
            !alive,
            "child PID {pid} should be killed and reaped on Drop"
        );

        // Dropping LinuxCapture must also drop ScreenCastHandle (closing pipewire_fd).
        let write_err = pipe_writer
            .write(&[1u8])
            .expect_err("pipewire_fd read end should be closed after Drop");
        assert_eq!(
            write_err.kind(),
            io::ErrorKind::BrokenPipe,
            "expected BrokenPipe once ScreenCastHandle is dropped, got {write_err:?}"
        );
    }

    #[test]
    fn linux_capture_runs_child_in_isolated_process_group() {
        let (read_fd, _write_fd) = create_cloexec_pipe();
        let handle = ScreenCastHandle::from_parts(42, read_fd);
        let args = vec![
            "-c".to_string(),
            "printf '%s\\n' \"$$\"; exec sleep 60".to_string(),
        ];
        let mut backend =
            LinuxCapture::spawn_with_handle(OsStr::new("/bin/sh"), &args, handle).unwrap();

        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        while !line.ends_with(b"\n") {
            let n = backend.read_chunk(&mut byte).unwrap();
            assert_eq!(n, 1, "child should emit its PID");
            line.push(byte[0]);
        }
        let pid: libc::pid_t = std::str::from_utf8(&line)
            .unwrap()
            .trim()
            .parse()
            .expect("valid numeric PID");

        // SAFETY: `getpgid` is safe to query for a live child PID.
        let child_pgid = unsafe { libc::getpgid(pid) };
        assert_eq!(
            child_pgid, pid,
            "child process must lead its own process group so terminal Ctrl+C does not race with clipaz"
        );

        drop(backend);
    }

    #[test]
    fn linux_capture_stop_handle_unblocks_in_flight_read_chunk() {
        use std::sync::mpsc;
        use std::thread;

        let (read_fd, _write_fd) = create_cloexec_pipe();
        let handle = ScreenCastHandle::from_parts(42, read_fd);
        let args = vec!["-c".to_string(), "printf 'R'; exec sleep 60".to_string()];
        let mut backend =
            LinuxCapture::spawn_with_handle(OsStr::new("/bin/sh"), &args, handle).unwrap();
        let stop_handle = backend
            .stop_handle()
            .expect("LinuxCapture must provide a stop_handle");

        let mut ready = [0u8; 1];
        assert_eq!(backend.read_chunk(&mut ready).unwrap(), 1);
        assert_eq!(&ready, b"R");

        let (entered_tx, entered_rx) = mpsc::channel();
        let reader = thread::spawn(move || {
            let _ = entered_tx.send(());
            let mut buf = [0u8; 16];
            backend.read_chunk(&mut buf)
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
    }
}
