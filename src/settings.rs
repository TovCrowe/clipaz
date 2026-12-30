use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::Config;

/// Default replay buffer length in seconds.
pub const DEFAULT_DURATION_SECS: u32 = 30;
/// Default capture frame rate in frames per second.
pub const DEFAULT_FPS: u32 = 60;
/// Default video encoding bitrate in megabits per second.
pub const DEFAULT_BITRATE_MBPS: u32 = 12;
/// Default zero-based monitor index (used on Windows).
pub const DEFAULT_MONITOR: u32 = 0;
/// Default global save hotkey (avoids `Alt+F10`, which NVIDIA overlay uses).
pub const DEFAULT_HOTKEY: &str = "Ctrl+F10";

/// Valid inclusive range for [`Settings::duration_secs`].
pub const DURATION_SECS_RANGE: RangeInclusive<u32> = 5..=120;
/// Valid inclusive range for [`Settings::fps`].
pub const FPS_RANGE: RangeInclusive<u32> = 15..=144;
/// Valid inclusive range for [`Settings::bitrate_mbps`].
pub const BITRATE_MBPS_RANGE: RangeInclusive<u32> = 2..=50;
/// Valid inclusive range for [`Settings::monitor`].
pub const MONITOR_RANGE: RangeInclusive<u32> = 0..=9;

/// Safety memory-cap multiplier per second per Mbps:
/// `2 * (1_000_000 bits/s / 8 bits/byte) = 250_000 bytes/(s * Mbps)`.
const CAP_BYTES_PER_SEC_PER_MBPS: u64 = 250_000;

/// Returns the default clip output directory: `<Videos>/clipaz`, or `clips` if
/// no user Videos directory is available.
pub fn default_output_dir() -> PathBuf {
    default_output_dir_from(dirs::video_dir())
}

fn default_output_dir_from(video_dir: Option<PathBuf>) -> PathBuf {
    video_dir
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join("clipaz"))
        .unwrap_or_else(|| PathBuf::from("clips"))
}

/// User-facing application settings persisted across restarts.
///
/// Deserializing `Settings` automatically supplies defaults for missing fields
/// and clamps out-of-range values into their documented ranges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RawSettings")]
pub struct Settings {
    /// Replay buffer duration in seconds (`5..=120`).
    pub duration_secs: u32,
    /// Target capture frame rate (`15..=144`).
    pub fps: u32,
    /// Target video bitrate in Mbps (`2..=50`).
    pub bitrate_mbps: u32,
    /// Zero-based monitor index (`0..=9`, used on Windows).
    pub monitor: u32,
    /// Directory where saved `.mp4` clips are written.
    pub output_dir: PathBuf,
    /// Global save hotkey chord (used on Windows).
    pub hotkey: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            duration_secs: DEFAULT_DURATION_SECS,
            fps: DEFAULT_FPS,
            bitrate_mbps: DEFAULT_BITRATE_MBPS,
            monitor: DEFAULT_MONITOR,
            output_dir: default_output_dir(),
            hotkey: DEFAULT_HOTKEY.to_string(),
        }
    }
}

impl Settings {
    /// Clamps numeric fields to their valid ranges and falls back to
    /// [`default_output_dir`] if `output_dir` is empty.
    #[must_use]
    pub fn clamped(mut self) -> Self {
        self.duration_secs = self
            .duration_secs
            .clamp(*DURATION_SECS_RANGE.start(), *DURATION_SECS_RANGE.end());
        self.fps = self.fps.clamp(*FPS_RANGE.start(), *FPS_RANGE.end());
        self.bitrate_mbps = self
            .bitrate_mbps
            .clamp(*BITRATE_MBPS_RANGE.start(), *BITRATE_MBPS_RANGE.end());
        self.monitor = self
            .monitor
            .clamp(*MONITOR_RANGE.start(), *MONITOR_RANGE.end());
        if self.output_dir.as_os_str().is_empty() {
            self.output_dir = default_output_dir();
        }
        self
    }

    /// Converts these settings into a validated capture [`Config`].
    ///
    /// Out-of-range fields are clamped first, and `max_buffer_bytes` is set to
    /// twice the expected encoded size (`duration_secs * bitrate_mbps * 125_000 * 2`)
    /// so it acts strictly as a safety limit.
    #[must_use]
    pub fn to_config(&self) -> Config {
        let clamped = self.clone().clamped();
        let max_buffer_bytes_u64 = u64::from(clamped.duration_secs)
            .saturating_mul(u64::from(clamped.bitrate_mbps))
            .saturating_mul(CAP_BYTES_PER_SEC_PER_MBPS);
        let max_buffer_bytes = usize::try_from(max_buffer_bytes_u64).unwrap_or(usize::MAX);

        Config {
            buffer_duration: Duration::from_secs(u64::from(clamped.duration_secs)),
            max_buffer_bytes,
            fps: clamped.fps,
            bitrate_kbps: clamped.bitrate_mbps.saturating_mul(1_000),
            output_dir: clamped.output_dir,
        }
    }
}

#[derive(Deserialize)]
#[serde(default)]
struct RawSettings {
    duration_secs: u32,
    fps: u32,
    bitrate_mbps: u32,
    monitor: u32,
    output_dir: PathBuf,
    hotkey: String,
}

impl Default for RawSettings {
    fn default() -> Self {
        let defaults = Settings::default();
        Self {
            duration_secs: defaults.duration_secs,
            fps: defaults.fps,
            bitrate_mbps: defaults.bitrate_mbps,
            monitor: defaults.monitor,
            output_dir: defaults.output_dir,
            hotkey: defaults.hotkey,
        }
    }
}

impl From<RawSettings> for Settings {
    fn from(raw: RawSettings) -> Self {
        Self {
            duration_secs: raw.duration_secs,
            fps: raw.fps,
            bitrate_mbps: raw.bitrate_mbps,
            monitor: raw.monitor,
            output_dir: raw.output_dir,
            hotkey: raw.hotkey,
        }
        .clamped()
    }
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde::de::value::{Error as DeError, MapDeserializer};

    use super::*;

    #[test]
    fn memory_cap_is_twice_expected_size() {
        // Default settings: 30s * 12 Mbps = 45 MB expected -> 90 MB cap.
        let default_cfg = Settings::default().to_config();
        assert_eq!(default_cfg.buffer_duration, Duration::from_secs(30));
        assert_eq!(default_cfg.max_buffer_bytes, 90_000_000);
        assert_eq!(default_cfg.fps, 60);
        assert_eq!(default_cfg.bitrate_kbps, 12_000);
        assert!(default_cfg.validate().is_ok());

        // Maximum settings: 120s * 50 Mbps = 750 MB expected -> 1.5 GB cap.
        let max_settings = Settings {
            duration_secs: *DURATION_SECS_RANGE.end(),
            fps: *FPS_RANGE.end(),
            bitrate_mbps: *BITRATE_MBPS_RANGE.end(),
            monitor: *MONITOR_RANGE.end(),
            output_dir: PathBuf::from("custom_clips"),
            hotkey: "Ctrl+F10".to_string(),
        };
        let max_cfg = max_settings.to_config();
        assert_eq!(max_cfg.buffer_duration, Duration::from_secs(120));
        assert_eq!(max_cfg.max_buffer_bytes, 1_500_000_000);
        assert_eq!(max_cfg.fps, 144);
        assert_eq!(max_cfg.bitrate_kbps, 50_000);
        assert_eq!(max_cfg.output_dir, PathBuf::from("custom_clips"));
        assert!(max_cfg.validate().is_ok());

        // Minimum settings: 5s * 2 Mbps = 1.25 MB expected -> 2.5 MB cap.
        let min_settings = Settings {
            duration_secs: *DURATION_SECS_RANGE.start(),
            fps: *FPS_RANGE.start(),
            bitrate_mbps: *BITRATE_MBPS_RANGE.start(),
            monitor: *MONITOR_RANGE.start(),
            ..Settings::default()
        };
        let min_cfg = min_settings.to_config();
        assert_eq!(min_cfg.buffer_duration, Duration::from_secs(5));
        assert_eq!(min_cfg.max_buffer_bytes, 2_500_000);
        assert_eq!(min_cfg.fps, 15);
        assert_eq!(min_cfg.bitrate_kbps, 2_000);
        assert!(min_cfg.validate().is_ok());
    }

    #[test]
    fn loaded_settings_are_clamped_to_range() {
        // Below-minimum values clamp up to the lower bounds, and empty output_dir falls back.
        let below = Settings {
            duration_secs: 0,
            fps: 1,
            bitrate_mbps: 0,
            monitor: 0,
            output_dir: PathBuf::new(),
            hotkey: "Ctrl+F9".to_string(),
        }
        .clamped();
        assert_eq!(below.duration_secs, 5);
        assert_eq!(below.fps, 15);
        assert_eq!(below.bitrate_mbps, 2);
        assert_eq!(below.monitor, 0);
        assert_eq!(below.output_dir, default_output_dir());
        assert_eq!(below.hotkey, "Ctrl+F9");

        // Above-maximum values clamp down to the upper bounds.
        let above = Settings {
            duration_secs: 999,
            fps: 500,
            bitrate_mbps: 200,
            monitor: 42,
            output_dir: PathBuf::from("my_clips"),
            hotkey: "Ctrl+F10".to_string(),
        }
        .clamped();
        assert_eq!(above.duration_secs, 120);
        assert_eq!(above.fps, 144);
        assert_eq!(above.bitrate_mbps, 50);
        assert_eq!(above.monitor, 9);
        assert_eq!(above.output_dir, PathBuf::from("my_clips"));

        // Deserialized settings from stored data are automatically clamped as well.
        let entries = [
            ("duration_secs", 1_000u32),
            ("fps", 5u32),
            ("bitrate_mbps", 999u32),
            ("monitor", 99u32),
        ];
        let de = MapDeserializer::<_, DeError>::new(entries.into_iter());
        let loaded = Settings::deserialize(de).expect("stored settings should deserialize");
        assert_eq!(loaded.duration_secs, 120);
        assert_eq!(loaded.fps, 15);
        assert_eq!(loaded.bitrate_mbps, 50);
        assert_eq!(loaded.monitor, 9);
        assert_eq!(loaded.output_dir, default_output_dir());
        assert_eq!(loaded.hotkey, DEFAULT_HOTKEY);
    }

    #[test]
    fn default_settings_match_spec() {
        let settings = Settings::default();
        assert_eq!(settings.duration_secs, 30);
        assert_eq!(settings.fps, 60);
        assert_eq!(settings.bitrate_mbps, 12);
        assert_eq!(settings.monitor, 0);
        assert_eq!(settings.hotkey, "Ctrl+F10");
        assert!(!settings.output_dir.as_os_str().is_empty());
    }

    #[test]
    fn default_output_dir_uses_videos_subfolder_or_clips_fallback() {
        assert_eq!(
            default_output_dir_from(Some(PathBuf::from("/home/alice/Videos"))),
            PathBuf::from("/home/alice/Videos/clipaz")
        );
        assert_eq!(default_output_dir_from(None), PathBuf::from("clips"));
        assert_eq!(
            default_output_dir_from(Some(PathBuf::new())),
            PathBuf::from("clips")
        );
    }

    #[test]
    fn to_config_clamps_unclamped_settings_without_overflow() {
        let huge = Settings {
            duration_secs: u32::MAX,
            fps: u32::MAX,
            bitrate_mbps: u32::MAX,
            monitor: u32::MAX,
            output_dir: PathBuf::new(),
            hotkey: String::new(),
        };
        let cfg = huge.to_config();
        assert_eq!(cfg.buffer_duration, Duration::from_secs(120));
        assert_eq!(cfg.max_buffer_bytes, 1_500_000_000);
        assert_eq!(cfg.fps, 144);
        assert_eq!(cfg.bitrate_kbps, 50_000);
        assert_eq!(cfg.output_dir, default_output_dir());
        assert!(cfg.validate().is_ok());
    }
}
