use std::error::Error;
use std::fmt;
use std::io;

/// Unified error type for `clipaz` operations.
#[derive(Debug)]
pub enum ClipazError {
    /// Configuration validation or CLI argument parsing failed.
    InvalidConfig(String),
    /// An underlying I/O operation failed.
    Io(io::Error),
    /// A capture backend failed to start.
    CaptureStart(String),
    /// Capture stopped unexpectedly.
    CaptureStopped,
    /// Attempted to save when no encoded bytes are buffered.
    EmptyBuffer,
    /// Saving/remuxing a clip failed.
    SaveFailed {
        exit_code: Option<i32>,
        stderr: String,
    },
}

impl fmt::Display for ClipazError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(msg) => write!(f, "invalid configuration: {msg}"),
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::CaptureStart(msg) => write!(f, "failed to start capture: {msg}"),
            Self::CaptureStopped => write!(f, "capture stopped"),
            Self::EmptyBuffer => write!(f, "clip buffer is empty"),
            Self::SaveFailed { exit_code, stderr } => {
                write!(f, "failed to save clip")?;
                if let Some(code) = exit_code {
                    write!(f, " (exit code {code})")?;
                }
                let detail = stderr.trim();
                if !detail.is_empty() {
                    write!(f, ": {detail}")?;
                }
                Ok(())
            }
        }
    }
}

impl Error for ClipazError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for ClipazError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_display_messages_are_non_empty_and_clear() {
        let invalid_config = ClipazError::InvalidConfig("fps must be greater than 0".to_string());
        let io_err = ClipazError::Io(io::Error::new(io::ErrorKind::NotFound, "missing file"));
        let capture_start = ClipazError::CaptureStart("portal permission denied".to_string());
        let capture_stopped = ClipazError::CaptureStopped;
        let empty_buffer = ClipazError::EmptyBuffer;
        let save_failed_with_code = ClipazError::SaveFailed {
            exit_code: Some(1),
            stderr: "invalid mpegts stream".to_string(),
        };
        let save_failed_without_code = ClipazError::SaveFailed {
            exit_code: None,
            stderr: "terminated by signal".to_string(),
        };

        let invalid_msg = invalid_config.to_string();
        assert!(!invalid_msg.is_empty());
        assert!(
            invalid_msg.contains("fps must be greater than 0"),
            "unexpected Display output: {invalid_msg}"
        );

        let io_msg = io_err.to_string();
        assert!(!io_msg.is_empty());
        assert!(
            io_msg.contains("missing file"),
            "unexpected Display output: {io_msg}"
        );

        let start_msg = capture_start.to_string();
        assert!(!start_msg.is_empty());
        assert!(
            start_msg.contains("portal permission denied"),
            "unexpected Display output: {start_msg}"
        );

        let stopped_msg = capture_stopped.to_string();
        assert!(!stopped_msg.is_empty());
        assert!(
            stopped_msg.to_lowercase().contains("stopped"),
            "unexpected Display output: {stopped_msg}"
        );

        let empty_msg = empty_buffer.to_string();
        assert!(!empty_msg.is_empty());
        assert!(
            empty_msg.to_lowercase().contains("empty"),
            "unexpected Display output: {empty_msg}"
        );

        let save_code_msg = save_failed_with_code.to_string();
        assert!(!save_code_msg.is_empty());
        assert!(
            save_code_msg.contains('1') && save_code_msg.contains("invalid mpegts stream"),
            "unexpected Display output: {save_code_msg}"
        );

        let save_sig_msg = save_failed_without_code.to_string();
        assert!(!save_sig_msg.is_empty());
        assert!(
            save_sig_msg.contains("terminated by signal"),
            "unexpected Display output: {save_sig_msg}"
        );
    }

    #[test]
    fn save_failed_display_omits_empty_or_whitespace_stderr() {
        let with_code_empty = ClipazError::SaveFailed {
            exit_code: Some(1),
            stderr: String::new(),
        };
        assert_eq!(
            with_code_empty.to_string(),
            "failed to save clip (exit code 1)"
        );

        let without_code_empty = ClipazError::SaveFailed {
            exit_code: None,
            stderr: String::new(),
        };
        assert_eq!(without_code_empty.to_string(), "failed to save clip");

        let with_code_whitespace = ClipazError::SaveFailed {
            exit_code: Some(2),
            stderr: "  \n\t ".to_string(),
        };
        assert_eq!(
            with_code_whitespace.to_string(),
            "failed to save clip (exit code 2)"
        );

        let without_code_whitespace = ClipazError::SaveFailed {
            exit_code: None,
            stderr: " \n ".to_string(),
        };
        assert_eq!(without_code_whitespace.to_string(), "failed to save clip");

        let with_code_padded = ClipazError::SaveFailed {
            exit_code: Some(1),
            stderr: "  muxing failed\n".to_string(),
        };
        assert_eq!(
            with_code_padded.to_string(),
            "failed to save clip (exit code 1): muxing failed"
        );
    }

    #[test]
    fn io_error_converts_into_clipaz_error() {
        fn trigger_io() -> Result<(), ClipazError> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"))?;
            Ok(())
        }

        let err = trigger_io().unwrap_err();
        match &err {
            ClipazError::Io(inner) => {
                assert_eq!(inner.kind(), io::ErrorKind::BrokenPipe);
                assert_eq!(inner.to_string(), "pipe closed");
            }
            other => panic!("expected ClipazError::Io, got {other:?}"),
        }
    }

    #[test]
    fn error_source_exposes_underlying_io_error() {
        let io_err = ClipazError::Io(io::Error::new(io::ErrorKind::PermissionDenied, "denied"));
        let source = io_err.source().expect("Io variant should expose source()");
        assert_eq!(source.to_string(), "denied");

        assert!(ClipazError::EmptyBuffer.source().is_none());
        assert!(ClipazError::CaptureStopped.source().is_none());
    }
}
