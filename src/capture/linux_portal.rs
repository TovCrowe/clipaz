use std::fmt;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};

use ashpd::desktop::screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType};
use ashpd::desktop::{PersistMode, Session};

use crate::error::ClipazError;

/// Live handle to an active XDG ScreenCast portal session and its PipeWire remote fd.
///
/// Dropping this handle closes the portal session and the PipeWire file descriptor.
pub struct ScreenCastHandle {
    node_id: u32,
    pipewire_fd: OwnedFd,
    session: Option<Session<Screencast>>,
}

impl fmt::Debug for ScreenCastHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScreenCastHandle")
            .field("node_id", &self.node_id)
            .field("has_session", &self.session.is_some())
            .finish_non_exhaustive()
    }
}

impl ScreenCastHandle {
    /// Creates a handle from raw parts without an active portal D-Bus session (for testing).
    #[cfg(test)]
    pub(crate) fn from_parts(node_id: u32, pipewire_fd: OwnedFd) -> Self {
        Self {
            node_id,
            pipewire_fd,
            session: None,
        }
    }

    /// Returns the PipeWire stream node ID selected by the user.
    pub fn node_id(&self) -> u32 {
        self.node_id
    }

    /// Borrows the PipeWire remote file descriptor granted by the ScreenCast portal.
    pub fn pipewire_fd(&self) -> BorrowedFd<'_> {
        self.pipewire_fd.as_fd()
    }
}

impl Drop for ScreenCastHandle {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            let _ = futures_lite::future::block_on(session.close());
        }
    }
}

/// Selects the first PipeWire stream node ID from a ScreenCast response.
pub(crate) fn select_stream_node_id(
    node_ids: impl IntoIterator<Item = u32>,
) -> Result<u32, ClipazError> {
    node_ids.into_iter().next().ok_or_else(|| {
        ClipazError::CaptureStart("ScreenCast portal returned no streams".to_string())
    })
}

/// Chooses the best supported cursor mode from the portal's advertised capabilities.
pub(crate) fn choose_cursor_mode(available: CursorMode) -> CursorMode {
    if available.contains(CursorMode::EMBEDDED) {
        CursorMode::EMBEDDED
    } else if available.contains(CursorMode::METADATA) {
        CursorMode::METADATA
    } else if available.contains(CursorMode::HIDDEN) {
        CursorMode::HIDDEN
    } else {
        CursorMode::EMBEDDED
    }
}

/// Opens the XDG Desktop ScreenCast portal picker and returns a [`ScreenCastHandle`]
/// containing the PipeWire remote fd and stream node ID.
///
/// # Errors
/// Returns [`ClipazError::CaptureStart`] if connecting to the portal fails, the user
/// cancels the picker, no streams are returned, or opening the PipeWire remote fails.
pub fn request_screen_cast() -> Result<ScreenCastHandle, ClipazError> {
    futures_lite::future::block_on(request_screen_cast_async())
}

async fn request_screen_cast_async() -> Result<ScreenCastHandle, ClipazError> {
    let proxy = Screencast::new().await.map_err(|err| {
        ClipazError::CaptureStart(format!("failed to connect to ScreenCast portal: {err}"))
    })?;

    let session = proxy
        .create_session(Default::default())
        .await
        .map_err(|err| {
            ClipazError::CaptureStart(format!("failed to create ScreenCast session: {err}"))
        })?;

    match negotiate_stream(&proxy, &session).await {
        Ok((node_id, pipewire_fd)) => Ok(ScreenCastHandle {
            node_id,
            pipewire_fd,
            session: Some(session),
        }),
        Err(err) => {
            let _ = session.close().await;
            Err(err)
        }
    }
}

async fn negotiate_stream(
    proxy: &Screencast,
    session: &Session<Screencast>,
) -> Result<(u32, OwnedFd), ClipazError> {
    let cursor_mode = match proxy.available_cursor_modes().await {
        Ok(available) => choose_cursor_mode(available),
        Err(_) => CursorMode::EMBEDDED,
    };

    let options = SelectSourcesOptions::default()
        .set_cursor_mode(cursor_mode)
        .set_sources(SourceType::MONITOR | SourceType::WINDOW)
        .set_multiple(false)
        .set_persist_mode(PersistMode::DoNot);

    proxy
        .select_sources(session, options)
        .await
        .and_then(|req| req.response())
        .map_err(|err| {
            ClipazError::CaptureStart(format!("failed to select ScreenCast sources: {err}"))
        })?;

    let response = proxy
        .start(session, None, Default::default())
        .await
        .and_then(|req| req.response())
        .map_err(|err| {
            ClipazError::CaptureStart(format!("failed to start ScreenCast session: {err}"))
        })?;

    let node_id = select_stream_node_id(response.streams().iter().map(|s| s.pipe_wire_node_id()))?;

    let pipewire_fd = proxy
        .open_pipe_wire_remote(session, Default::default())
        .await
        .map_err(|err| {
            ClipazError::CaptureStart(format!("failed to open PipeWire remote fd: {err}"))
        })?;

    Ok((node_id, pipewire_fd))
}

#[cfg(test)]
mod tests {
    use std::os::fd::{AsRawFd, OwnedFd};

    use super::*;

    fn create_test_pipe() -> (OwnedFd, OwnedFd) {
        let (reader, writer) = std::io::pipe().expect("std::io::pipe should succeed");
        (OwnedFd::from(reader), OwnedFd::from(writer))
    }

    #[test]
    fn select_stream_node_id_returns_first_node_id() {
        assert_eq!(select_stream_node_id([42, 99]).unwrap(), 42);
        assert_eq!(select_stream_node_id([7]).unwrap(), 7);
    }

    #[test]
    fn select_stream_node_id_rejects_empty_stream_list() {
        let err = select_stream_node_id([]).unwrap_err();
        assert!(
            matches!(err, ClipazError::CaptureStart(ref msg) if !msg.is_empty()),
            "expected CaptureStart for empty stream list, got {err:?}"
        );
    }

    #[test]
    fn choose_cursor_mode_prefers_embedded_then_metadata_then_hidden() {
        let all = CursorMode::HIDDEN | CursorMode::EMBEDDED | CursorMode::METADATA;
        assert_eq!(choose_cursor_mode(all), CursorMode::EMBEDDED);
        assert_eq!(
            choose_cursor_mode(CursorMode::HIDDEN | CursorMode::METADATA),
            CursorMode::METADATA
        );
        assert_eq!(choose_cursor_mode(CursorMode::HIDDEN), CursorMode::HIDDEN);
        assert_eq!(
            choose_cursor_mode(CursorMode::empty()),
            CursorMode::EMBEDDED
        );
    }

    #[test]
    fn screen_cast_handle_is_send_and_exposes_node_id_and_fd() {
        fn assert_send_debug<T: Send + fmt::Debug>() {}
        assert_send_debug::<ScreenCastHandle>();

        let (read_fd, _write_fd) = create_test_pipe();
        let expected_raw = read_fd.as_raw_fd();
        let handle = ScreenCastHandle::from_parts(123, read_fd);

        assert_eq!(handle.node_id(), 123);
        assert_eq!(handle.pipewire_fd().as_raw_fd(), expected_raw);
    }
}
