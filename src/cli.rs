use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use crate::config::Config;
use crate::error::ClipazError;

const BYTES_PER_MIB: usize = 1024 * 1024;

/// Parsed and validated command-line options for `clipaz`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliOptions {
    /// Validated runtime configuration.
    pub config: Config,
    /// When `true`, use the `gst-launch-1.0` `videotestsrc` backend instead of live desktop capture.
    pub test_pattern: bool,
}

/// Parses CLI arguments (excluding the program name, e.g. `std::env::args().skip(1)`)
/// and validates the resulting [`Config`].
///
/// # Errors
/// Returns [`ClipazError::InvalidConfig`] if an unknown flag, invalid value, missing value,
/// arithmetic overflow, or invalid configuration value is encountered.
pub fn parse_args<I, S>(args: I) -> Result<CliOptions, ClipazError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut config = Config::default();
    let mut test_pattern = false;
    let mut iter = args.into_iter();

    while let Some(raw_arg) = iter.next() {
        let arg = raw_arg.as_ref();
        let (flag, inline_value) = match arg.split_once('=') {
            Some((name, val)) if name.starts_with("--") => (name, Some(val)),
            _ => (arg, None),
        };

        match flag {
            "--duration" => {
                let raw = take_value(flag, inline_value, &mut iter)?;
                let secs: u64 = parse_value(flag, &raw)?;
                config.buffer_duration = Duration::from_secs(secs);
            }
            "--max-mb" => {
                let raw = take_value(flag, inline_value, &mut iter)?;
                let mb: usize = parse_value(flag, &raw)?;
                config.max_buffer_bytes = mb.checked_mul(BYTES_PER_MIB).ok_or_else(|| {
                    ClipazError::InvalidConfig(format!(
                        "value for {flag} overflows addressable buffer size: {raw}"
                    ))
                })?;
            }
            "--fps" => {
                let raw = take_value(flag, inline_value, &mut iter)?;
                config.fps = parse_value(flag, &raw)?;
            }
            "--bitrate" => {
                let raw = take_value(flag, inline_value, &mut iter)?;
                config.bitrate_kbps = parse_value(flag, &raw)?;
            }
            "--output" => {
                let raw = take_value(flag, inline_value, &mut iter)?;
                config.output_dir = PathBuf::from(raw);
            }
            "--test-pattern" => {
                if inline_value.is_some() {
                    return Err(ClipazError::InvalidConfig(
                        "--test-pattern does not take a value".to_string(),
                    ));
                }
                test_pattern = true;
            }
            _ => {
                return Err(ClipazError::InvalidConfig(format!(
                    "unknown argument: {arg}"
                )));
            }
        }
    }

    config.validate()?;

    Ok(CliOptions {
        config,
        test_pattern,
    })
}

/// Returns a concise usage string listing supported CLI flags.
pub fn usage() -> &'static str {
    "Usage: clipaz [OPTIONS]\n\
     \n\
     Options:\n\
       --duration <SECONDS>   Replay buffer duration in seconds (default: 30)\n\
       --max-mb <MIB>         Maximum replay buffer size in MiB (default: 256)\n\
       --fps <FPS>            Capture frame rate (default: 60)\n\
       --bitrate <KBPS>       Target H.264 bitrate in kbps (default: 12000)\n\
       --output <DIR>         Output directory for saved clips (default: clips)\n\
       --test-pattern         Use GStreamer videotestsrc instead of live desktop capture"
}

fn take_value<I, S>(
    flag: &str,
    inline_value: Option<&str>,
    iter: &mut I,
) -> Result<String, ClipazError>
where
    I: Iterator<Item = S>,
    S: AsRef<str>,
{
    if let Some(val) = inline_value {
        return Ok(val.to_string());
    }

    iter.next()
        .map(|s| s.as_ref().to_string())
        .ok_or_else(|| ClipazError::InvalidConfig(format!("missing value for {flag}")))
}

fn parse_value<T: FromStr>(flag: &str, raw: &str) -> Result<T, ClipazError> {
    raw.parse::<T>()
        .map_err(|_| ClipazError::InvalidConfig(format!("invalid value for {flag}: '{raw}'")))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Duration;

    use super::*;

    #[test]
    fn cli_uses_defaults_when_no_flags_passed() {
        let options = parse_args(std::iter::empty::<&str>()).expect("empty args should succeed");

        assert_eq!(options.config, Config::default());
        assert!(!options.test_pattern);
    }

    #[test]
    fn cli_parses_all_supported_flags() {
        let options = parse_args([
            "--duration",
            "15",
            "--max-mb",
            "128",
            "--fps",
            "30",
            "--bitrate",
            "8000",
            "--output",
            "/tmp/my-clips",
            "--test-pattern",
        ])
        .expect("all supported flags should parse cleanly");

        assert_eq!(options.config.buffer_duration, Duration::from_secs(15));
        assert_eq!(options.config.max_buffer_bytes, 128 * 1024 * 1024);
        assert_eq!(options.config.fps, 30);
        assert_eq!(options.config.bitrate_kbps, 8_000);
        assert_eq!(options.config.output_dir, PathBuf::from("/tmp/my-clips"));
        assert!(options.test_pattern);
    }

    #[test]
    fn cli_parses_equals_flag_syntax() {
        let options = parse_args([
            "--duration=45",
            "--max-mb=64",
            "--fps=120",
            "--bitrate=16000",
            "--output=out/clips",
            "--test-pattern",
        ])
        .expect("--flag=value syntax should parse cleanly");

        assert_eq!(options.config.buffer_duration, Duration::from_secs(45));
        assert_eq!(options.config.max_buffer_bytes, 64 * 1024 * 1024);
        assert_eq!(options.config.fps, 120);
        assert_eq!(options.config.bitrate_kbps, 16_000);
        assert_eq!(options.config.output_dir, PathBuf::from("out/clips"));
        assert!(options.test_pattern);
    }

    #[test]
    fn cli_rejects_unknown_flags_and_invalid_values() {
        let invalid_cases: &[&[&str]] = &[
            &["--unknown"],
            &["--unknown=1"],
            &["positional"],
            &["-d", "10"],
            &["--duration"],
            &["--duration", "abc"],
            &["--duration", "-5"],
            &["--duration", "0"],
            &["--max-mb"],
            &["--max-mb", "not-a-number"],
            &["--max-mb", "0"],
            &["--max-mb", "999999999999999999"],
            &["--fps"],
            &["--fps", "sixty"],
            &["--fps", "0"],
            &["--bitrate"],
            &["--bitrate", "-100"],
            &["--bitrate", "0"],
            &["--output"],
            &["--output", ""],
            &["--output="],
            &["--test-pattern=true"],
        ];

        for args in invalid_cases {
            let err = parse_args(*args).expect_err(&format!("expected failure for args {args:?}"));
            assert!(
                matches!(err, ClipazError::InvalidConfig(ref msg) if !msg.is_empty()),
                "expected InvalidConfig for args {args:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn cli_usage_mentions_all_supported_flags() {
        let text = usage();
        for flag in [
            "--duration",
            "--max-mb",
            "--fps",
            "--bitrate",
            "--output",
            "--test-pattern",
        ] {
            assert!(
                text.contains(flag),
                "usage text should mention {flag}: {text}"
            );
        }
    }
}
