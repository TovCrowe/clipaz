use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use clipaz::app::App;
use clipaz::capture::test_pattern::TestPatternCapture;
use clipaz::config::Config;
use clipaz::saver::FfmpegSaver;

struct TempTestDir {
    path: PathBuf,
}

impl TempTestDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "clipaz-e2e-{}-{}-{}",
            std::process::id(),
            label,
            id
        ));
        fs::create_dir_all(&path).expect("create E2E temp directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
#[ignore]
fn e2e_records_test_pattern_and_saves_playable_mp4() {
    let temp_dir = TempTestDir::new("test-pattern");
    // Use a 2-second buffer while recording for ~3 seconds so sliding-window eviction
    // drops initial stream bytes, exercising Global Invariant 4 (inline SPS/PPS + frequent IDR).
    let config = Config {
        buffer_duration: Duration::from_secs(2),
        max_buffer_bytes: 32 * 1024 * 1024,
        fps: 30,
        bitrate_kbps: 2_000,
        output_dir: temp_dir.path().to_path_buf(),
    };

    let backend =
        TestPatternCapture::start(&config).expect("gst-launch-1.0 test pattern should start");
    let mut app = App::start(config, backend, FfmpegSaver::new()).expect("App::start should work");

    // Record ~3 seconds of live test-pattern video into the ring buffer.
    thread::sleep(Duration::from_secs(3));

    assert!(
        app.last_error().is_none(),
        "capture backend reported unexpected error: {:?}",
        app.last_error()
    );
    let stats = app.stats();
    assert!(
        stats.total_bytes > 0 && stats.chunk_count > 0,
        "ring buffer should contain captured MPEG-TS bytes, got {stats:?}"
    );

    let metadata = app
        .save_clip()
        .expect("save_clip should remux a valid .mp4");
    app.shutdown();

    assert!(
        metadata.path.is_file(),
        "saved clip must exist on disk: {}",
        metadata.path.display()
    );
    assert_eq!(metadata.path.extension(), Some(OsStr::new("mp4")));
    assert!(metadata.bytes_written > 0, "saved clip must be non-empty");
    assert_eq!(
        fs::metadata(&metadata.path).expect("stat saved clip").len(),
        metadata.bytes_written
    );

    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(&metadata.path)
        .output()
        .expect("ffprobe should be installed and runnable");

    assert!(
        probe.status.success(),
        "ffprobe failed (status {:?}): {}",
        probe.status.code(),
        String::from_utf8_lossy(&probe.stderr)
    );

    let probe_stdout = String::from_utf8_lossy(&probe.stdout);
    let mut codec_name = None;
    let mut duration_secs = None;
    for line in probe_stdout.lines() {
        if let Some(val) = line.strip_prefix("codec_name=") {
            codec_name = Some(val.trim().to_string());
        } else if let Some(val) = line.strip_prefix("duration=") {
            duration_secs = val.trim().parse::<f64>().ok();
        }
    }

    assert_eq!(
        codec_name.as_deref(),
        Some("h264"),
        "expected H.264 video stream in ffprobe output:\n{probe_stdout}"
    );
    let duration = duration_secs
        .unwrap_or_else(|| panic!("expected numeric duration in ffprobe output:\n{probe_stdout}"));
    assert!(
        duration.is_finite() && duration > 0.0,
        "expected positive duration, got {duration}s in:\n{probe_stdout}"
    );
}
