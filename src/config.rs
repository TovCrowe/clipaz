use std::path::PathBuf;
use std::time::Duration;

use crate::error::ClipazError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub buffer_duration: Duration,
    pub max_buffer_bytes: usize,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub output_dir: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            buffer_duration: Duration::from_secs(30),
            max_buffer_bytes: 256 * 1024 * 1024,
            fps: 60,
            bitrate_kbps: 12_000,
            output_dir: PathBuf::from("clips"),
        }
    }
}

impl Config {
    /// Validates that all configuration fields are positive and non-empty.
    ///
    /// # Errors
    /// Returns [`ClipazError::InvalidConfig`] if any field is zero or `output_dir` is empty.
    pub fn validate(&self) -> Result<(), ClipazError> {
        if self.buffer_duration.is_zero() {
            return Err(ClipazError::InvalidConfig(
                "buffer_duration must be greater than 0".to_string(),
            ));
        }
        if self.max_buffer_bytes == 0 {
            return Err(ClipazError::InvalidConfig(
                "max_buffer_bytes must be greater than 0".to_string(),
            ));
        }
        if self.fps == 0 {
            return Err(ClipazError::InvalidConfig(
                "fps must be greater than 0".to_string(),
            ));
        }
        if self.bitrate_kbps == 0 {
            return Err(ClipazError::InvalidConfig(
                "bitrate_kbps must be greater than 0".to_string(),
            ));
        }
        if self.output_dir.as_os_str().is_empty() {
            return Err(ClipazError::InvalidConfig(
                "output_dir cannot be empty".to_string(),
            ));
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_valid() {
        let cfg = Config::default();

        assert_eq!(cfg.buffer_duration, Duration::from_secs(30));
        assert_eq!(cfg.max_buffer_bytes, 256 * 1024 * 1024);
        assert_eq!(cfg.fps, 60);
        assert_eq!(cfg.bitrate_kbps, 12_000);
        assert_eq!(cfg.output_dir, PathBuf::from("clips"));
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn config_validate_returns_invalid_config_variant() {
        let cfg = Config {
            fps: 0,
            ..Config::default()
        };

        let err = cfg.validate().unwrap_err();
        assert!(
            matches!(err, ClipazError::InvalidConfig(ref msg) if !msg.is_empty()),
            "expected ClipazError::InvalidConfig with non-empty message, got {err:?}"
        );
    }

    #[test]
    fn rejects_zero_buffer_duration() {
        let cfg = Config {
            buffer_duration: Duration::ZERO,
            ..Config::default()
        };

        let err = cfg.validate().unwrap_err();
        assert!(
            matches!(err, ClipazError::InvalidConfig(ref msg) if msg.contains("buffer_duration")),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn rejects_zero_max_buffer_bytes() {
        let cfg = Config {
            max_buffer_bytes: 0,
            ..Config::default()
        };

        let err = cfg.validate().unwrap_err();
        assert!(
            matches!(err, ClipazError::InvalidConfig(ref msg) if msg.contains("max_buffer_bytes")),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn rejects_zero_fps() {
        let cfg = Config {
            fps: 0,
            ..Config::default()
        };

        let err = cfg.validate().unwrap_err();
        assert!(
            matches!(err, ClipazError::InvalidConfig(ref msg) if msg.contains("fps")),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn rejects_zero_bitrate() {
        let cfg = Config {
            bitrate_kbps: 0,
            ..Config::default()
        };

        let err = cfg.validate().unwrap_err();
        assert!(
            matches!(err, ClipazError::InvalidConfig(ref msg) if msg.contains("bitrate_kbps")),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn rejects_empty_output_dir() {
        let cfg = Config {
            output_dir: PathBuf::new(),
            ..Config::default()
        };

        let err = cfg.validate().unwrap_err();
        assert!(
            matches!(err, ClipazError::InvalidConfig(ref msg) if msg.contains("output_dir")),
            "unexpected error: {err:?}"
        );
    }
}
