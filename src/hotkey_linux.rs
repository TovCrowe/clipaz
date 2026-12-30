//! Global save hotkey on Linux through the XDG `GlobalShortcuts` portal.
//!
//! A dedicated thread owns the portal session. It never touches the UI thread
//! except to publish a [`LinuxHotkeyStatus`] and request a repaint, and key
//! presses go straight to the capture engine as [`Command::Save`].

use std::cell::RefCell;
use std::fs;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use ashpd::AppID;
use ashpd::desktop::Session;
use ashpd::desktop::global_shortcuts::{
    Activated, GlobalShortcuts, NewShortcut, Shortcut, ShortcutsChanged,
};
use ashpd::zbus;
use async_io::Timer;
use futures_lite::future;
use futures_lite::stream::{Boxed, StreamExt};

use crate::engine::Command;

/// App ID under which the portal stores clipaz's shortcuts.
pub const APP_ID: &str = "io.github.TovCrowe.clipaz";

/// Portal ID of the only shortcut clipaz binds.
pub const SAVE_CLIP_ID: &str = "save-clip";

const SAVE_CLIP_DESCRIPTION: &str = "Save replay clip";
/// Suggested trigger in XDG Shortcuts syntax; the desktop has the final say.
const PREFERRED_TRIGGER: &str = "CTRL+F10";

const PORTAL_BUS_NAME: &str = "org.freedesktop.portal.Desktop";

/// First portal version that supports `ConfigureShortcuts`.
const CONFIGURE_MIN_VERSION: u32 = 2;

/// How long registration is retried while the portal notices a new desktop entry.
const REGISTER_RETRY_FOR: Duration = Duration::from_secs(2);
const REGISTER_RETRY_DELAY: Duration = Duration::from_millis(100);
/// How long one setup call may go unanswered before the portal counts as stuck.
/// Longer than the retry window, since the first call may have to start the portal.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// Pause before binding again after a portal restart, so a crash loop stays cheap.
const RECONNECT_DELAY: Duration = Duration::from_millis(500);
/// Upper bound for each D-Bus cleanup call, so a stuck portal cannot hang exit.
const CLOSE_TIMEOUT: Duration = Duration::from_millis(500);

/// State of the Linux global save hotkey, as shown in the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinuxHotkeyStatus {
    /// The portal has not answered yet (a permission dialog may be open).
    Binding,
    /// The shortcut is active.
    Bound {
        /// Key description supplied by the desktop, or `None` if no key is set.
        trigger: Option<String>,
        /// Whether the portal can open its own shortcut configuration.
        can_configure: bool,
        /// Why the last attempt to open that configuration failed.
        configure_error: Option<String>,
    },
    /// The hotkey cannot be used, with the reason.
    Unavailable(String),
}

/// Why a portal session ended without being asked to stop.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SessionEnd {
    /// The portal process went away, taking the session with it. Worth binding again.
    PortalRestarted,
    Failed(String),
}

impl From<String> for SessionEnd {
    fn from(reason: String) -> Self {
        Self::Failed(reason)
    }
}

/// Shortcut ID and user-readable trigger, detached from the portal types.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BoundShortcut {
    id: String,
    trigger: String,
}

impl From<&Shortcut> for BoundShortcut {
    fn from(shortcut: &Shortcut) -> Self {
        Self {
            id: shortcut.id().to_string(),
            trigger: shortcut.trigger_description().to_string(),
        }
    }
}

/// Cheap handle the window uses to read the status and ask for configuration.
#[derive(Debug, Clone)]
pub struct HotkeyHandle {
    status: Arc<Mutex<LinuxHotkeyStatus>>,
    configure_tx: async_channel::Sender<()>,
}

impl HotkeyHandle {
    /// Returns a snapshot of the current hotkey status.
    pub fn status(&self) -> LinuxHotkeyStatus {
        self.status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Asks the watcher to open the desktop's shortcut settings, without blocking.
    pub fn request_configure(&self) {
        // A full queue means a request is already pending, so dropping this one is fine.
        let _ = self.configure_tx.try_send(());
    }
}

/// Background thread that owns the portal session for the global save hotkey.
///
/// Dropping the watcher stops it: the portal session is closed and the thread joined.
pub struct PortalHotkeyWatcher {
    handle: HotkeyHandle,
    stop_tx: async_channel::Sender<()>,
    thread: Option<thread::JoinHandle<()>>,
}

impl PortalHotkeyWatcher {
    /// Starts binding the hotkey in the background.
    ///
    /// `on_change` runs on the watcher thread after every status change. Failures
    /// are reported as [`LinuxHotkeyStatus::Unavailable`], never as a startup error.
    pub fn spawn<F>(engine_tx: mpsc::Sender<Command>, on_change: F) -> Self
    where
        F: Fn() + Send + 'static,
    {
        Self::spawn_with(on_change, async move |stop_rx, configure_rx, publish| {
            watch(&engine_tx, &configure_rx, &stop_rx, publish).await
        })
    }

    /// Runs `run` on the watcher thread and publishes its error as `Unavailable`.
    ///
    /// `run` must return once its first argument, the stop channel, is closed.
    fn spawn_with<F, R>(on_change: F, run: R) -> Self
    where
        F: Fn() + Send + 'static,
        R: AsyncFnOnce(
                async_channel::Receiver<()>,
                async_channel::Receiver<()>,
                &dyn Fn(LinuxHotkeyStatus),
            ) -> Result<(), String>
            + Send
            + 'static,
    {
        let status = Arc::new(Mutex::new(LinuxHotkeyStatus::Binding));
        let (configure_tx, configure_rx) = async_channel::bounded(1);
        let (stop_tx, stop_rx) = async_channel::bounded(1);

        let thread_status = Arc::clone(&status);
        let spawned = thread::Builder::new()
            .name("clipaz-hotkey".to_string())
            .spawn(move || {
                let publish = |next: LinuxHotkeyStatus| {
                    set_status(&thread_status, next);
                    on_change();
                };
                if let Err(reason) = future::block_on(run(stop_rx, configure_rx, &publish)) {
                    publish(LinuxHotkeyStatus::Unavailable(reason));
                }
            });

        let thread = match spawned {
            Ok(thread) => Some(thread),
            Err(err) => {
                set_status(
                    &status,
                    LinuxHotkeyStatus::Unavailable(format!("could not start hotkey thread: {err}")),
                );
                None
            }
        };

        Self {
            handle: HotkeyHandle {
                status,
                configure_tx,
            },
            stop_tx,
            thread,
        }
    }

    /// Returns a handle for displaying and configuring the hotkey.
    pub fn handle(&self) -> HotkeyHandle {
        self.handle.clone()
    }

    /// Closes the portal session and waits for the thread to finish.
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop_tx.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for PortalHotkeyWatcher {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn set_status(status: &Mutex<LinuxHotkeyStatus>, next: LinuxHotkeyStatus) {
    *status.lock().unwrap_or_else(PoisonError::into_inner) = next;
}

/// Runs `work` until it finishes, or returns `None` as soon as `stop_rx` closes.
async fn until_stopped<T>(
    stop_rx: &async_channel::Receiver<()>,
    work: impl Future<Output = T>,
) -> Option<T> {
    future::or(
        async {
            let _ = stop_rx.recv().await;
            None
        },
        async { Some(work.await) },
    )
    .await
}

/// Waits for `work` for at most `limit`, returning `None` if it takes longer.
async fn within<T>(limit: Duration, work: impl Future<Output = T>) -> Option<T> {
    future::or(async { Some(work.await) }, async {
        Timer::after(limit).await;
        None
    })
    .await
}

/// Runs the hotkey until `stop_rx` closes (`Ok`) or the portal fails (`Err`).
async fn watch(
    engine_tx: &mpsc::Sender<Command>,
    configure_rx: &async_channel::Receiver<()>,
    stop_rx: &async_channel::Receiver<()>,
    publish: &dyn Fn(LinuxHotkeyStatus),
) -> Result<(), String> {
    // Only once per launch: if the program file is replaced while clipaz runs,
    // its path is no longer valid for the entry when the portal restarts.
    install_desktop_entry()?;
    rebind_after_restarts(stop_rx, publish, RECONNECT_DELAY, async || {
        connect_and_run(engine_tx, configure_rx, stop_rx, publish).await
    })
    .await
}

/// Repeats `run` for as long as it ends because the portal restarted.
async fn rebind_after_restarts(
    stop_rx: &async_channel::Receiver<()>,
    publish: &dyn Fn(LinuxHotkeyStatus),
    delay: Duration,
    mut run: impl AsyncFnMut() -> Result<(), SessionEnd>,
) -> Result<(), String> {
    loop {
        match run().await {
            Ok(()) => return Ok(()),
            Err(SessionEnd::Failed(reason)) => return Err(reason),
            Err(SessionEnd::PortalRestarted) => {
                publish(LinuxHotkeyStatus::Binding);
                if until_stopped(stop_rx, Timer::after(delay)).await.is_none() {
                    return Ok(());
                }
            }
        }
    }
}

async fn connect_and_run(
    engine_tx: &mpsc::Sender<Command>,
    configure_rx: &async_channel::Receiver<()>,
    stop_rx: &async_channel::Receiver<()>,
    publish: &dyn Fn(LinuxHotkeyStatus),
) -> Result<(), SessionEnd> {
    // The portal fixes a connection's app ID at its first call, so the hotkey
    // cannot share ashpd's global connection with screen capture.
    let Some(connection) = until_stopped(stop_rx, zbus::Connection::session()).await else {
        return Ok(());
    };
    let connection = connection.map_err(|err| format!("could not connect to D-Bus: {err}"))?;

    let result = run_session(&connection, engine_tx, configure_rx, stop_rx, publish).await;

    // Leaving the bus also makes the portal drop a session or dialog that was
    // still being set up when the window closed.
    let _ = within(CLOSE_TIMEOUT, connection.close()).await;
    result
}

async fn run_session(
    connection: &zbus::Connection,
    engine_tx: &mpsc::Sender<Command>,
    configure_rx: &async_channel::Receiver<()>,
    stop_rx: &async_channel::Receiver<()>,
    publish: &dyn Fn(LinuxHotkeyStatus),
) -> Result<(), SessionEnd> {
    let setup = start_shortcuts(
        async || Ok(register_app_id(connection).await?),
        async || {
            within(REPLY_TIMEOUT, open_session(connection))
                .await
                .unwrap_or_else(|| Err(NOT_RESPONDING.to_string()))
                .map_err(SessionEnd::Failed)
        },
        async |opened: &mut PortalSession| {
            // No time limit: this waits for the user to answer the dialog.
            future::or(
                session_end(&mut opened.closed, &mut opened.owner_changed),
                async { Ok(bind_save_shortcut(&opened.portal, &opened.session).await?) },
            )
            .await
        },
    );
    let Some(ready) = until_stopped(stop_rx, setup).await else {
        return Ok(());
    };
    let (opened, shortcuts) = ready?;
    let PortalSession {
        portal,
        session,
        mut activated,
        mut changed,
        mut closed,
        mut owner_changed,
    } = opened;

    let can_configure = supports_configure(portal.version());
    let current = RefCell::new(status_from_shortcuts(&shortcuts, can_configure));
    let show = |next: LinuxHotkeyStatus| {
        current.replace(next.clone());
        publish(next);
    };
    publish(current.borrow().clone());

    let activations = async {
        while let Some(event) = activated.next().await {
            dispatch_activation(event.shortcut_id(), engine_tx);
        }
        Err(lost_connection())
    };
    let changes = async {
        while let Some(event) = changed.next().await {
            let shortcuts: Vec<_> = event.shortcuts().iter().map(BoundShortcut::from).collect();
            show(status_from_shortcuts(&shortcuts, can_configure));
        }
        Err(lost_connection())
    };
    // Runs beside the activation loop so an open settings window cannot delay saves.
    let configuration = async {
        while configure_rx.recv().await.is_ok() {
            let error = portal
                .configure_shortcuts(&session, None, Default::default())
                .await
                .err()
                .map(|err| err.to_string());
            let next = with_configure_error(current.borrow().clone(), error);
            show(next);
        }
        future::pending().await
    };
    let events = future::or(
        activations,
        future::or(
            changes,
            future::or(session_end(&mut closed, &mut owner_changed), configuration),
        ),
    );
    let result = until_stopped(stop_rx, events).await.unwrap_or(Ok(()));

    if result != Err(SessionEnd::PortalRestarted) {
        let _ = within(CLOSE_TIMEOUT, session.close()).await;
    }
    result
}

const NOT_RESPONDING: &str = "the desktop portal is not responding";

fn lost_connection() -> SessionEnd {
    SessionEnd::Failed("lost the connection to the desktop portal".to_string())
}

/// Waits until the portal closes the session or restarts. Never returns `Ok`.
async fn session_end<T>(
    closed: &mut Boxed<()>,
    owner_changed: &mut Boxed<()>,
) -> Result<T, SessionEnd> {
    future::or(
        // Checked first: a portal that exits may also close its sessions.
        async {
            match owner_changed.next().await {
                Some(()) => Err(SessionEnd::PortalRestarted),
                None => Err(lost_connection()),
            }
        },
        async {
            match closed.next().await {
                Some(()) => Err(SessionEnd::Failed(
                    "the desktop closed the shortcut session".to_string(),
                )),
                None => Err(lost_connection()),
            }
        },
    )
    .await
}

/// Registers the app ID, opens a session and binds the shortcut, in that order.
///
/// A failed step stops the sequence: a session without the app ID would store the
/// shortcut under the wrong app. Binding always happens, because shortcuts from
/// earlier sessions stay inactive until they are bound again.
async fn start_shortcuts<S, E>(
    register_app_id: impl AsyncFnOnce() -> Result<(), E>,
    create_session: impl AsyncFnOnce() -> Result<S, E>,
    bind: impl AsyncFnOnce(&mut S) -> Result<Vec<BoundShortcut>, E>,
) -> Result<(S, Vec<BoundShortcut>), E> {
    register_app_id().await?;
    let mut session = create_session().await?;
    let shortcuts = bind(&mut session).await?;
    Ok((session, shortcuts))
}

async fn register_app_id(connection: &zbus::Connection) -> Result<(), String> {
    let app_id = AppID::try_from(APP_ID).map_err(|err| err.to_string())?;
    // The portal may not have noticed a new desktop entry yet, so errors are retried.
    retry(
        REGISTER_RETRY_FOR,
        REGISTER_RETRY_DELAY,
        REPLY_TIMEOUT,
        async || {
            ashpd::register_host_app_with_connection(connection.clone(), app_id.clone())
                .await
                .map_err(|err| format!("could not register clipaz with the desktop portal: {err}"))
        },
    )
    .await
}

/// Repeats a failing `attempt` for up to `retry_for`, pausing `delay` in between.
///
/// An attempt that gets no answer within `reply_timeout` fails at once.
async fn retry(
    retry_for: Duration,
    delay: Duration,
    reply_timeout: Duration,
    attempt: impl AsyncFn() -> Result<(), String>,
) -> Result<(), String> {
    let deadline = Instant::now() + retry_for;
    loop {
        match within(reply_timeout, attempt()).await {
            Some(Ok(())) => return Ok(()),
            Some(Err(_)) if Instant::now() < deadline => {
                Timer::after(delay).await;
            }
            Some(Err(err)) => return Err(err),
            None => return Err(NOT_RESPONDING.to_string()),
        }
    }
}

/// An open portal session and the signal streams that report on it.
struct PortalSession {
    portal: GlobalShortcuts,
    session: Session<GlobalShortcuts>,
    activated: Boxed<Activated>,
    changed: Boxed<ShortcutsChanged>,
    /// Yields when the portal closes the session.
    closed: Boxed<()>,
    /// Yields when the portal process exits or is replaced.
    owner_changed: Boxed<()>,
}

/// Opens the session and subscribes to its signals before anything is bound, so
/// no early key press, change or close is missed.
async fn open_session(connection: &zbus::Connection) -> Result<PortalSession, String> {
    let open = async {
        let owner_changed = zbus::fdo::DBusProxy::new(connection)
            .await?
            .receive_name_owner_changed_with_args(&[(0, PORTAL_BUS_NAME)])
            .await?
            .map(|_| ())
            .boxed();
        let closed = receive_session_closed(connection).await?;
        let portal = GlobalShortcuts::with_connection(connection.clone()).await?;
        let session = portal.create_session(Default::default()).await?;
        let activated = portal.receive_activated().await?.boxed();
        let changed = portal.receive_shortcuts_changed().await?.boxed();
        Ok::<_, ashpd::Error>(PortalSession {
            portal,
            session,
            activated,
            changed,
            closed,
            owner_changed,
        })
    };
    open.await
        .map_err(|err| format!("global shortcuts are not available: {err}"))
}

/// Subscribes to `Closed` for the sessions of this connection.
///
/// `ashpd`'s own stream borrows the session, so it cannot be stored beside it.
async fn receive_session_closed(connection: &zbus::Connection) -> zbus::Result<Boxed<()>> {
    // Session paths contain the caller's bus name, e.g. `:1.42` as `1_42`.
    let owner = connection
        .unique_name()
        .map(|name| name.trim_start_matches(':').replace('.', "_"))
        .unwrap_or_default();
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.freedesktop.portal.Session")
        .member("Closed")
        .path_namespace(format!("/org/freedesktop/portal/desktop/session/{owner}"))
        .build()?;
    let stream = zbus::MessageStream::for_match_rule(rule, connection, None).await?;
    Ok(stream
        .filter_map(|message| message.ok().map(|_| ()))
        .boxed())
}

async fn bind_save_shortcut(
    portal: &GlobalShortcuts,
    session: &Session<GlobalShortcuts>,
) -> Result<Vec<BoundShortcut>, String> {
    let shortcut =
        NewShortcut::new(SAVE_CLIP_ID, SAVE_CLIP_DESCRIPTION).preferred_trigger(PREFERRED_TRIGGER);
    let response = portal
        .bind_shortcuts(session, &[shortcut], None, Default::default())
        .await
        .and_then(|request| request.response())
        .map_err(|err| format!("the shortcut was not set up: {err}"))?;
    Ok(response
        .shortcuts()
        .iter()
        .map(BoundShortcut::from)
        .collect())
}

fn supports_configure(portal_version: u32) -> bool {
    portal_version >= CONFIGURE_MIN_VERSION
}

/// Records the outcome of opening the shortcut settings; other states are unchanged.
fn with_configure_error(status: LinuxHotkeyStatus, error: Option<String>) -> LinuxHotkeyStatus {
    match status {
        LinuxHotkeyStatus::Bound {
            trigger,
            can_configure,
            ..
        } => LinuxHotkeyStatus::Bound {
            trigger,
            can_configure,
            configure_error: error,
        },
        other => other,
    }
}

fn status_from_shortcuts(shortcuts: &[BoundShortcut], can_configure: bool) -> LinuxHotkeyStatus {
    match shortcuts.iter().find(|s| s.id == SAVE_CLIP_ID) {
        Some(shortcut) => {
            let trigger = shortcut.trigger.trim();
            LinuxHotkeyStatus::Bound {
                trigger: (!trigger.is_empty()).then(|| trigger.to_string()),
                can_configure,
                configure_error: None,
            }
        }
        None => LinuxHotkeyStatus::Unavailable("the desktop did not allow the shortcut".into()),
    }
}

fn dispatch_activation(shortcut_id: &str, engine_tx: &mpsc::Sender<Command>) {
    if shortcut_id == SAVE_CLIP_ID {
        let _ = engine_tx.send(Command::Save);
    }
}

/// Writes the desktop entry the portal needs in order to accept [`APP_ID`].
fn install_desktop_entry() -> Result<(), String> {
    let exe = std::env::current_exe()
        .map_err(|err| format!("could not find the clipaz program: {err}"))?;
    let entry = desktop_entry(&exe)?;
    let applications = dirs::data_dir()
        .ok_or_else(|| "could not find the user data folder".to_string())?
        .join("applications");
    write_desktop_entry(&applications, &entry)
        .map_err(|err| format!("could not install the desktop entry: {err}"))?;
    Ok(())
}

/// Writes `entry` into `applications` unless it is already there unchanged.
fn write_desktop_entry(applications: &Path, entry: &str) -> io::Result<PathBuf> {
    let path = applications.join(format!("{APP_ID}.desktop"));
    if fs::read(&path).is_ok_and(|current| current == entry.as_bytes()) {
        return Ok(path);
    }
    fs::create_dir_all(applications)?;
    // Rename into place so the portal never reads a half-written entry.
    let temp = applications.join(format!(".{APP_ID}.{}.tmp", std::process::id()));
    let written = fs::write(&temp, entry).and_then(|()| fs::rename(&temp, &path));
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written.map(|()| path)
}

fn desktop_entry(exe: &Path) -> Result<String, String> {
    let exe = exe
        .to_str()
        .filter(|path| path.starts_with('/') && !path.chars().any(char::is_control))
        .ok_or_else(|| {
            format!(
                "the program path cannot be used in a desktop entry: {}",
                exe.display()
            )
        })?;
    // The spec escapes `%` as `%%`, but GLib then looks for a program with that
    // literal name and rejects the entry, so the portal could never accept it.
    if exe.contains('%') {
        return Err(format!(
            "the program path contains \"%\", which the desktop portal cannot handle: {exe}"
        ));
    }
    Ok(format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=clipaz\n\
         Comment=Replay-buffer screen recorder\n\
         Exec={}\n\
         Terminal=false\n\
         Categories=AudioVideo;Recorder;\n\
         StartupWMClass=clipaz\n",
        quote_exec(exe)
    ))
}

/// Quotes a program path for the `Exec` key.
///
/// Two escaping levels apply: characters that are special inside a quoted
/// argument get a backslash, and every backslash is then doubled because `Exec`
/// is itself an escaped string value. `%` never gets here, see [`desktop_entry`].
fn quote_exec(path: &str) -> String {
    let mut quoted = String::with_capacity(path.len() + 2);
    quoted.push('"');
    for ch in path.chars() {
        match ch {
            '\\' => quoted.push_str(r"\\\\"),
            '"' | '`' | '$' => {
                quoted.push_str(r"\\");
                quoted.push(ch);
            }
            _ => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    fn shortcut(id: &str, trigger: &str) -> BoundShortcut {
        BoundShortcut {
            id: id.to_string(),
            trigger: trigger.to_string(),
        }
    }

    #[test]
    fn app_id_is_accepted_by_ashpd() {
        assert!(AppID::try_from(APP_ID).is_ok());
    }

    #[test]
    fn desktop_entry_quotes_absolute_exec_path_and_sets_wm_class() {
        let entry = desktop_entry(Path::new("/opt/my apps/clipaz")).unwrap();
        let lines: Vec<_> = entry.lines().collect();
        assert_eq!(lines[0], "[Desktop Entry]");
        assert!(lines.contains(&"Type=Application"));
        assert!(lines.contains(&"Name=clipaz"));
        assert!(lines.contains(&r#"Exec="/opt/my apps/clipaz""#));
        assert!(lines.contains(&"StartupWMClass=clipaz"));

        let special = desktop_entry(Path::new(r#"/a$b"c\d"#)).unwrap();
        assert!(
            special
                .lines()
                .any(|line| line == r#"Exec="/a\\$b\\"c\\\\d""#),
            "unexpected entry: {special}"
        );

        let percent = desktop_entry(Path::new("/a%b/clipaz")).unwrap_err();
        assert!(percent.contains("contains \"%\""), "got: {percent}");
        assert!(desktop_entry(Path::new("target/clipaz")).is_err());
        assert!(desktop_entry(Path::new("/a\nExec=evil")).is_err());
    }

    #[test]
    fn write_desktop_entry_creates_and_replaces_only_when_content_differs() {
        let dir = std::env::temp_dir().join(format!("clipaz_entry_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let applications = dir.join("applications");

        let path = write_desktop_entry(&applications, "one").unwrap();
        assert_eq!(path, applications.join("io.github.TovCrowe.clipaz.desktop"));
        assert_eq!(fs::read_to_string(&path).unwrap(), "one");
        let first_modified = fs::metadata(&path).unwrap().modified().unwrap();

        write_desktop_entry(&applications, "one").unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().modified().unwrap(),
            first_modified
        );

        write_desktop_entry(&applications, "two").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "two");
        assert_eq!(fs::read_dir(&applications).unwrap().count(), 1);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn start_registers_app_id_before_creating_session() {
        let calls = RefCell::new(Vec::new());
        let result: Result<_, String> = future::block_on(start_shortcuts(
            async || {
                calls.borrow_mut().push("register");
                Ok(())
            },
            async || {
                calls.borrow_mut().push("create");
                Ok(7)
            },
            async |session: &mut i32| {
                assert_eq!(*session, 7);
                calls.borrow_mut().push("bind");
                Ok(vec![])
            },
        ));
        assert_eq!(result, Ok((7, vec![])));
        assert_eq!(*calls.borrow(), ["register", "create", "bind"]);
    }

    #[test]
    fn start_does_not_create_session_when_registration_fails() {
        let later_calls = Cell::new(0);
        let result = future::block_on(start_shortcuts(
            async || Err("no app ID".to_string()),
            async || {
                later_calls.set(later_calls.get() + 1);
                Ok(())
            },
            async |_: &mut ()| {
                later_calls.set(later_calls.get() + 1);
                Ok(vec![])
            },
        ));
        assert_eq!(result, Err("no app ID".to_string()));
        assert_eq!(later_calls.get(), 0);
    }

    #[test]
    fn start_binds_even_when_shortcut_was_bound_in_an_earlier_session() {
        // The fake portal remembers the shortcut, but only binding activates it.
        let remembered = vec![shortcut(SAVE_CLIP_ID, "Meta+F9")];
        let bound = Cell::new(false);
        let result: Result<_, String> = future::block_on(start_shortcuts(
            async || Ok(()),
            async || Ok(remembered.clone()),
            async |stored: &mut Vec<BoundShortcut>| {
                bound.set(true);
                Ok(stored.clone())
            },
        ));
        assert!(bound.get());
        assert_eq!(result.unwrap().1, remembered);
    }

    #[test]
    fn start_reports_unavailable_when_bind_fails() {
        let (changed_tx, changed_rx) = mpsc::channel();
        let watcher = PortalHotkeyWatcher::spawn_with(
            move || {
                let _ = changed_tx.send(());
            },
            async |_stop, _configure, _publish| {
                start_shortcuts(
                    async || Ok(()),
                    async || Ok(()),
                    async |_: &mut ()| Err("declined".to_string()),
                )
                .await
                .map(|_| ())
            },
        );
        changed_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("a failure must be published and repaint the window");
        assert_eq!(
            watcher.handle().status(),
            LinuxHotkeyStatus::Unavailable("declined".to_string())
        );
    }

    #[test]
    fn stop_ends_a_watcher_whose_setup_never_completes() {
        let watcher = PortalHotkeyWatcher::spawn_with(
            || {},
            async |stop, _configure, _publish| {
                until_stopped(&stop, future::pending::<()>()).await;
                Ok(())
            },
        );
        let handle = watcher.handle();
        // Stop on another thread, so a regression fails here instead of hanging.
        let (done_tx, done_rx) = mpsc::channel();
        thread::spawn(move || {
            watcher.stop();
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("stop() must end the watcher thread");
        assert_eq!(handle.status(), LinuxHotkeyStatus::Binding);
    }

    #[test]
    fn portal_restart_binds_again_but_failure_does_not() {
        let (_stop_tx, stop_rx) = async_channel::bounded(1);
        let runs = Cell::new(0);
        let published = RefCell::new(Vec::new());
        let result = future::block_on(rebind_after_restarts(
            &stop_rx,
            &|status| published.borrow_mut().push(status),
            Duration::ZERO,
            async || {
                runs.set(runs.get() + 1);
                match runs.get() {
                    1 => Err(SessionEnd::PortalRestarted),
                    _ => Err(SessionEnd::Failed("declined".to_string())),
                }
            },
        ));
        assert_eq!(result, Err("declined".to_string()));
        assert_eq!(runs.get(), 2);
        assert_eq!(*published.borrow(), [LinuxHotkeyStatus::Binding]);
    }

    #[test]
    fn session_end_tells_a_restart_from_a_closed_session() {
        use futures_lite::stream;

        let mut quiet = stream::pending().boxed();
        let mut fired = stream::once(()).boxed();
        assert_eq!(
            future::block_on(session_end::<()>(&mut quiet, &mut fired)),
            Err(SessionEnd::PortalRestarted)
        );
        let mut fired = stream::once(()).boxed();
        assert!(matches!(
            future::block_on(session_end::<()>(&mut fired, &mut quiet)),
            Err(SessionEnd::Failed(_))
        ));
    }

    #[test]
    fn retry_repeats_errors_until_the_deadline() {
        const LONG: Duration = Duration::from_secs(60);
        let calls = Cell::new(0);
        let result = future::block_on(retry(LONG, Duration::ZERO, LONG, async || {
            calls.set(calls.get() + 1);
            if calls.get() < 3 {
                Err("not yet".to_string())
            } else {
                Ok(())
            }
        }));
        assert_eq!((result, calls.get()), (Ok(()), 3));

        let result = future::block_on(retry(Duration::ZERO, Duration::ZERO, LONG, async || {
            Err("still missing".to_string())
        }));
        assert_eq!(result, Err("still missing".to_string()));
    }

    #[test]
    fn retry_gives_up_when_the_portal_never_replies() {
        let result = future::block_on(retry(
            Duration::from_secs(60),
            Duration::ZERO,
            Duration::from_millis(10),
            async || future::pending().await,
        ));
        assert_eq!(result, Err(NOT_RESPONDING.to_string()));
    }

    #[test]
    fn configure_is_supported_from_portal_version_2() {
        assert!(!supports_configure(1));
        assert!(supports_configure(2));
        assert!(supports_configure(3));
    }

    #[test]
    fn configure_error_is_shown_on_a_bound_hotkey_and_cleared() {
        let bound = status_from_shortcuts(&[shortcut(SAVE_CLIP_ID, "Ctrl+F10")], true);
        let failed = with_configure_error(bound.clone(), Some("no window".to_string()));
        assert_eq!(
            failed,
            LinuxHotkeyStatus::Bound {
                trigger: Some("Ctrl+F10".to_string()),
                can_configure: true,
                configure_error: Some("no window".to_string()),
            }
        );
        assert_eq!(with_configure_error(failed, None), bound);
    }

    #[test]
    fn status_from_shortcuts_reports_bound_trigger_or_not_set() {
        let other = shortcut("other", "F1");
        assert_eq!(
            status_from_shortcuts(&[other.clone(), shortcut(SAVE_CLIP_ID, "Ctrl+F10")], true),
            LinuxHotkeyStatus::Bound {
                trigger: Some("Ctrl+F10".to_string()),
                can_configure: true,
                configure_error: None,
            }
        );
        assert_eq!(
            status_from_shortcuts(&[shortcut(SAVE_CLIP_ID, " ")], false),
            LinuxHotkeyStatus::Bound {
                trigger: None,
                can_configure: false,
                configure_error: None,
            }
        );
        assert!(matches!(
            status_from_shortcuts(&[other], true),
            LinuxHotkeyStatus::Unavailable(_)
        ));
    }

    #[test]
    fn dispatch_activation_sends_save_only_for_save_clip_id() {
        let (tx, rx) = mpsc::channel();
        dispatch_activation("other", &tx);
        assert!(rx.try_recv().is_err());
        dispatch_activation(SAVE_CLIP_ID, &tx);
        assert_eq!(rx.try_recv(), Ok(Command::Save));
        assert!(rx.try_recv().is_err());
    }

    /// Manual check against the running desktop portal, up to but not including
    /// the bind dialog: `cargo test live_portal -- --ignored --nocapture`.
    /// Installs the desktop entry for the current user.
    #[test]
    #[ignore = "needs a live desktop portal and writes the user's desktop entry"]
    fn live_portal_accepts_app_id_and_opens_a_session() {
        install_desktop_entry().unwrap();
        future::block_on(async {
            let connection = zbus::Connection::session().await.unwrap();
            register_app_id(&connection).await.unwrap();
            let opened = open_session(&connection).await.unwrap();
            println!("GlobalShortcuts version {}", opened.portal.version());
            opened.session.close().await.unwrap();
        });
    }
}
