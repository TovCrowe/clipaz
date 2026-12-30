//! Global save hotkey on Linux through the XDG `GlobalShortcuts` portal.
//!
//! A dedicated thread owns the portal session. It never touches the UI thread
//! except to publish a [`LinuxHotkeyStatus`] and request a repaint, and key
//! presses go straight to the capture engine as [`Command::Save`].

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

/// First portal version that supports `ConfigureShortcuts`.
const CONFIGURE_MIN_VERSION: u32 = 2;

/// How long registration is retried while the portal notices a new desktop entry.
const REGISTER_RETRY_FOR: Duration = Duration::from_secs(2);
const REGISTER_RETRY_DELAY: Duration = Duration::from_millis(100);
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
    },
    /// The hotkey cannot be used, with the reason.
    Unavailable(String),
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
                if let Err(reason) =
                    future::block_on(watch(&engine_tx, &configure_rx, &stop_rx, &publish))
                {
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

/// Runs the hotkey until `stop_rx` closes (`Ok`) or the portal fails (`Err`).
async fn watch(
    engine_tx: &mpsc::Sender<Command>,
    configure_rx: &async_channel::Receiver<()>,
    stop_rx: &async_channel::Receiver<()>,
    publish: &impl Fn(LinuxHotkeyStatus),
) -> Result<(), String> {
    let stopped = async {
        let _ = stop_rx.recv().await;
        Ok(None)
    };
    // The portal fixes a connection's app ID at its first call, so the hotkey
    // cannot share ashpd's global connection with screen capture.
    let connect = async {
        zbus::Connection::session()
            .await
            .map(Some)
            .map_err(|err| format!("could not connect to D-Bus: {err}"))
    };
    let Some(connection) = future::or(stopped, connect).await? else {
        return Ok(());
    };

    let result = run_session(&connection, engine_tx, configure_rx, stop_rx, publish).await;

    // Leaving the bus also makes the portal drop a session or dialog that was
    // still being set up when the window closed.
    with_timeout(connection.close()).await;
    result
}

async fn run_session(
    connection: &zbus::Connection,
    engine_tx: &mpsc::Sender<Command>,
    configure_rx: &async_channel::Receiver<()>,
    stop_rx: &async_channel::Receiver<()>,
    publish: &impl Fn(LinuxHotkeyStatus),
) -> Result<(), String> {
    let stopped = async {
        let _ = stop_rx.recv().await;
        Ok(None)
    };
    let setup = async {
        install_desktop_entry()?;
        start_shortcuts(
            async || register_app_id(connection).await,
            async || open_session(connection).await,
            async |opened: &PortalSession| {
                bind_save_shortcut(&opened.portal, &opened.session).await
            },
        )
        .await
        .map(Some)
    };
    let Some((opened, shortcuts)) = future::or(stopped, setup).await? else {
        return Ok(());
    };
    let PortalSession {
        portal,
        session,
        mut activated,
        mut changed,
    } = opened;

    let can_configure = portal.version() >= CONFIGURE_MIN_VERSION;
    publish(status_from_shortcuts(&shortcuts, can_configure));

    let stopped = async {
        let _ = stop_rx.recv().await;
        Ok(())
    };
    let activations = async {
        while let Some(event) = activated.next().await {
            dispatch_activation(event.shortcut_id(), engine_tx);
        }
        Err("lost the connection to the desktop portal".to_string())
    };
    let changes = async {
        while let Some(event) = changed.next().await {
            let shortcuts: Vec<_> = event.shortcuts().iter().map(BoundShortcut::from).collect();
            publish(status_from_shortcuts(&shortcuts, can_configure));
        }
        Err("lost the connection to the desktop portal".to_string())
    };
    let session_closed = async {
        let mut closed = session
            .receive_closed()
            .await
            .map_err(|err| format!("could not watch the shortcut session: {err}"))?
            .boxed_local();
        closed.next().await;
        Err("the desktop closed the shortcut session".to_string())
    };
    // Runs beside the activation loop so an open settings window cannot delay saves.
    let configuration = async {
        while configure_rx.recv().await.is_ok() {
            if let Err(err) = portal
                .configure_shortcuts(&session, None, Default::default())
                .await
            {
                eprintln!("Warning: could not open shortcut settings: {err}");
            }
        }
        future::pending().await
    };

    let result = future::or(
        stopped,
        future::or(
            activations,
            future::or(changes, future::or(session_closed, configuration)),
        ),
    )
    .await;

    with_timeout(session.close()).await;
    result
}

/// Waits for a cleanup call for at most [`CLOSE_TIMEOUT`], ignoring its outcome.
async fn with_timeout<T>(cleanup: impl Future<Output = T>) {
    future::or(
        async {
            let _ = cleanup.await;
        },
        async {
            Timer::after(CLOSE_TIMEOUT).await;
        },
    )
    .await;
}

/// Registers the app ID, opens a session and binds the shortcut, in that order.
///
/// A failed step stops the sequence: a session without the app ID would store the
/// shortcut under the wrong app. Binding always happens, exactly once, because
/// shortcuts from earlier sessions stay inactive until they are bound again.
async fn start_shortcuts<S>(
    register_app_id: impl AsyncFnOnce() -> Result<(), String>,
    create_session: impl AsyncFnOnce() -> Result<S, String>,
    bind: impl AsyncFnOnce(&S) -> Result<Vec<BoundShortcut>, String>,
) -> Result<(S, Vec<BoundShortcut>), String> {
    register_app_id().await?;
    let session = create_session().await?;
    let shortcuts = bind(&session).await?;
    Ok((session, shortcuts))
}

async fn register_app_id(connection: &zbus::Connection) -> Result<(), String> {
    let deadline = Instant::now() + REGISTER_RETRY_FOR;
    loop {
        let app_id = AppID::try_from(APP_ID).map_err(|err| err.to_string())?;
        match ashpd::register_host_app_with_connection(connection.clone(), app_id).await {
            Ok(()) => return Ok(()),
            // The portal may not have noticed a new desktop entry yet.
            Err(_) if Instant::now() < deadline => {
                Timer::after(REGISTER_RETRY_DELAY).await;
            }
            Err(err) => {
                return Err(format!(
                    "could not register clipaz with the desktop portal: {err}"
                ));
            }
        }
    }
}

/// An open portal session and the signal streams that report on it.
struct PortalSession {
    portal: GlobalShortcuts,
    session: Session<GlobalShortcuts>,
    activated: Boxed<Activated>,
    changed: Boxed<ShortcutsChanged>,
}

/// Opens the session and subscribes to its signals before anything is bound, so
/// no early key press or change is missed.
async fn open_session(connection: &zbus::Connection) -> Result<PortalSession, String> {
    let open = async {
        let portal = GlobalShortcuts::with_connection(connection.clone()).await?;
        let session = portal.create_session(Default::default()).await?;
        let activated = portal.receive_activated().await?.boxed();
        let changed = portal.receive_shortcuts_changed().await?.boxed();
        Ok::<_, ashpd::Error>(PortalSession {
            portal,
            session,
            activated,
            changed,
        })
    };
    open.await
        .map_err(|err| format!("global shortcuts are not available: {err}"))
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

fn status_from_shortcuts(shortcuts: &[BoundShortcut], can_configure: bool) -> LinuxHotkeyStatus {
    match shortcuts.iter().find(|s| s.id == SAVE_CLIP_ID) {
        Some(shortcut) => {
            let trigger = shortcut.trigger.trim();
            LinuxHotkeyStatus::Bound {
                trigger: (!trigger.is_empty()).then(|| trigger.to_string()),
                can_configure,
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
/// is itself an escaped string value. `%` is doubled as it starts a field code.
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
            '%' => quoted.push_str("%%"),
            _ => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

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

        let special = desktop_entry(Path::new(r#"/a$b"c\d%e"#)).unwrap();
        assert!(
            special
                .lines()
                .any(|line| line == r#"Exec="/a\\$b\\"c\\\\d%%e""#),
            "unexpected entry: {special}"
        );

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
        let result = future::block_on(start_shortcuts(
            async || {
                calls.borrow_mut().push("register");
                Ok(())
            },
            async || {
                calls.borrow_mut().push("create");
                Ok(7)
            },
            async |session: &i32| {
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
            async |_: &()| {
                later_calls.set(later_calls.get() + 1);
                Ok(vec![])
            },
        ));
        assert_eq!(result, Err("no app ID".to_string()));
        assert_eq!(later_calls.get(), 0);
    }

    #[test]
    fn start_binds_once_even_when_shortcut_was_bound_in_an_earlier_session() {
        // The fake portal remembers the shortcut, but only binding activates it.
        let remembered = vec![shortcut(SAVE_CLIP_ID, "Meta+F9")];
        let binds = Cell::new(0);
        let (_, shortcuts) = future::block_on(start_shortcuts(
            async || Ok(()),
            async || Ok(remembered.clone()),
            async |stored: &Vec<BoundShortcut>| {
                binds.set(binds.get() + 1);
                Ok(stored.clone())
            },
        ))
        .unwrap();
        assert_eq!(binds.get(), 1);
        assert_eq!(shortcuts, remembered);
    }

    #[test]
    fn start_reports_unavailable_when_bind_fails() {
        let result = future::block_on(start_shortcuts(
            async || Ok(()),
            async || Ok(()),
            async |_: &()| Err("declined".to_string()),
        ));
        // `PortalHotkeyWatcher` publishes this reason as `Unavailable`.
        assert_eq!(result, Err("declined".to_string()));
    }

    #[test]
    fn status_from_shortcuts_reports_bound_trigger_or_not_set() {
        let other = shortcut("other", "F1");
        assert_eq!(
            status_from_shortcuts(&[other.clone(), shortcut(SAVE_CLIP_ID, "Ctrl+F10")], true),
            LinuxHotkeyStatus::Bound {
                trigger: Some("Ctrl+F10".to_string()),
                can_configure: true,
            }
        );
        assert_eq!(
            status_from_shortcuts(&[shortcut(SAVE_CLIP_ID, " ")], false),
            LinuxHotkeyStatus::Bound {
                trigger: None,
                can_configure: false,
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
