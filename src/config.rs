use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone)]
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
    pub fn validate(&self) -> Result<(), String> {
        if self.buffer_duration.is_zero() {
            return Err("buffer_duration must be greater than 0".to_string());
        }
        if self.max_buffer_bytes == 0 {
            return Err("max_buffer_bytes must be greater than 0".to_string());
        }
        if self.fps == 0 {
            return Err("fps must be greater than 0".to_string());
        }
        if self.bitrate_kbps == 0 {
            return Err("bitrate_kbps must be greater than 0".to_string());
        }
        if self.output_dir.as_os_str().is_empty() {
            return Err("output_dir cannot be empty".to_string());
        }

        Ok(())
    }
}
