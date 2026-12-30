use std::sync::{Mutex, PoisonError, mpsc};

use global_hotkey::hotkey::{HotKey, HotKeyParseError};
use global_hotkey::{
    Error as GlobalHotKeyError, GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
};

use crate::engine::Command;

/// Parses a user-entered hotkey chord (such as `"Ctrl+F10"`) into a [`HotKey`].
///
/// Leading and trailing whitespace is ignored. Empty strings and invalid chords
/// return a short human-readable error suitable for display beside the Hotkey field.
pub fn parse_hotkey(input: &str) -> Result<HotKey, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Hotkey cannot be empty".to_string());
    }

    trimmed
        .parse::<HotKey>()
        .map_err(|err| format_parse_error(&err, trimmed))
}

fn format_parse_error(err: &HotKeyParseError, input: &str) -> String {
    match err {
        HotKeyParseError::UnsupportedKey(key) => format!("Unknown key \"{key}\""),
        HotKeyParseError::EmptyToken(_) => format!("Invalid hotkey \"{input}\""),
        HotKeyParseError::InvalidFormat(_) => {
            format!("Invalid hotkey \"{input}\" (example: Ctrl+F10)")
        }
    }
}

fn format_register_error(err: &GlobalHotKeyError, input: &str) -> String {
    match err {
        GlobalHotKeyError::AlreadyRegistered(_) => format!("\"{input}\" is already in use"),
        GlobalHotKeyError::FailedToRegister(msg) => {
            format!("Could not register \"{input}\": {msg}")
        }
        GlobalHotKeyError::OsError(io_err) => {
            format!("Could not register \"{input}\": {io_err}")
        }
        GlobalHotKeyError::HotKeyParseError(parse_err) => format_parse_error(parse_err, input),
        other => other.to_string(),
    }
}

/// Switches the active global hotkey to `new_hotkey`.
///
/// Registers the new hotkey **before** unregistering `current` so that an invalid
/// or already-taken chord never drops the working hotkey. If `new_hotkey` parses
/// to the same [`HotKey`] already stored in `current`, this is a no-op so Windows
/// does not reject it as already registered.
pub fn rebind<R, U>(
    current: &mut Option<HotKey>,
    new_hotkey: &str,
    mut register: R,
    mut unregister: U,
) -> Result<HotKey, String>
where
    R: FnMut(HotKey) -> Result<(), String>,
    U: FnMut(HotKey) -> Result<(), String>,
{
    let next = parse_hotkey(new_hotkey)?;
    if *current == Some(next) {
        return Ok(next);
    }

    register(next)?;
    if let Some(old) = current.replace(next) {
        let _ = unregister(old);
    }
    Ok(next)
}

/// Installs the process-wide `global-hotkey` event handler that sends
/// [`Command::Save`] straight to the capture engine on key press, bypassing UI
/// rendering so saves work while minimized or behind fullscreen games.
///
/// Only [`HotKeyState::Pressed`] events trigger a save; releases are ignored.
pub fn install_event_handler(engine_tx: mpsc::Sender<Command>) {
    let tx = Mutex::new(engine_tx);
    GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
        let sender = tx.lock().unwrap_or_else(PoisonError::into_inner);
        dispatch_hotkey_event(event, &sender);
    }));
}

fn dispatch_hotkey_event(event: GlobalHotKeyEvent, engine_tx: &mpsc::Sender<Command>) {
    if event.state == HotKeyState::Pressed {
        let _ = engine_tx.send(Command::Save);
    }
}

/// Owns the Windows [`GlobalHotKeyManager`] and currently registered save hotkey.
///
/// Must be created and dropped on the UI thread running the Win32 event loop.
pub struct HotkeyController {
    manager: GlobalHotKeyManager,
    current: Option<HotKey>,
}

impl HotkeyController {
    /// Creates a new Windows global hotkey manager on the current thread.
    pub fn new() -> Result<Self, String> {
        let manager = GlobalHotKeyManager::new()
            .map_err(|err| format!("Could not initialize global hotkeys: {err}"))?;
        Ok(Self {
            manager,
            current: None,
        })
    }

    /// Returns `true` if a global hotkey is currently registered with Windows.
    pub fn is_registered(&self) -> bool {
        self.current.is_some()
    }

    /// Rebinds the global save hotkey to `new_hotkey`, keeping any previously
    /// registered hotkey active if parsing or OS registration fails.
    pub fn rebind(&mut self, new_hotkey: &str) -> Result<HotKey, String> {
        let trimmed = new_hotkey.trim();
        let manager = &self.manager;
        rebind(
            &mut self.current,
            trimmed,
            |hk| {
                manager
                    .register(hk)
                    .map_err(|err| format_register_error(&err, trimmed))
            },
            |hk| manager.unregister(hk).map_err(|err| err.to_string()),
        )
    }
}

impl Drop for HotkeyController {
    fn drop(&mut self) {
        if let Some(active) = self.current.take() {
            let _ = self.manager.unregister(active);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::sync::mpsc;

    use global_hotkey::hotkey::{Code, HotKey, Modifiers};
    use global_hotkey::{GlobalHotKeyEvent, HotKeyState};

    use crate::engine::Command;
    use crate::settings::DEFAULT_HOTKEY;

    use super::{dispatch_hotkey_event, parse_hotkey, rebind};

    #[test]
    fn default_hotkey_is_valid() {
        let parsed = parse_hotkey(DEFAULT_HOTKEY).expect("default hotkey should parse");
        assert_eq!(parsed, HotKey::new(Some(Modifiers::CONTROL), Code::F10));
    }

    #[test]
    fn rebind_switches_to_the_new_hotkey() {
        let old = parse_hotkey("Ctrl+F10").expect("old hotkey should parse");
        let expected_new = parse_hotkey("Ctrl+Shift+F9").expect("new hotkey should parse");
        let mut current = Some(old);
        let ops = RefCell::new(Vec::new());

        let result = rebind(
            &mut current,
            "Ctrl+Shift+F9",
            |hk| {
                ops.borrow_mut().push(("register", hk));
                Ok(())
            },
            |hk| {
                ops.borrow_mut().push(("unregister", hk));
                Ok(())
            },
        );

        assert_eq!(result, Ok(expected_new));
        assert_eq!(current, Some(expected_new));
        assert_eq!(
            *ops.borrow(),
            vec![("register", expected_new), ("unregister", old)]
        );
    }

    #[test]
    fn rebind_keeps_old_hotkey_when_new_one_is_invalid() {
        let old = parse_hotkey("Ctrl+F10").expect("old hotkey should parse");
        let mut current = Some(old);
        let mut register_calls = 0usize;
        let mut unregister_calls = 0usize;

        for invalid in ["NotAKey", "", "   ", "Ctrl+", "Ctrl+Shift"] {
            let result = rebind(
                &mut current,
                invalid,
                |_| {
                    register_calls += 1;
                    Ok(())
                },
                |_| {
                    unregister_calls += 1;
                    Ok(())
                },
            );

            assert!(
                result.is_err(),
                "hotkey {invalid:?} should be rejected as invalid"
            );
            assert_eq!(current, Some(old));
        }

        assert_eq!(register_calls, 0);
        assert_eq!(unregister_calls, 0);
    }

    #[test]
    fn rebind_keeps_old_hotkey_when_new_one_is_taken() {
        let old = parse_hotkey("Ctrl+F10").expect("old hotkey should parse");
        let attempted_new = parse_hotkey("Alt+F10").expect("new hotkey should parse");
        let mut current = Some(old);
        let mut registered = Vec::new();
        let mut unregistered = Vec::new();

        let result = rebind(
            &mut current,
            "Alt+F10",
            |hk| {
                registered.push(hk);
                Err("\"Alt+F10\" is already in use".to_string())
            },
            |hk| {
                unregistered.push(hk);
                Ok(())
            },
        );

        assert_eq!(result, Err("\"Alt+F10\" is already in use".to_string()));
        assert_eq!(current, Some(old));
        assert_eq!(registered, vec![attempted_new]);
        assert!(
            unregistered.is_empty(),
            "old hotkey must stay registered when registering the new one fails"
        );
    }

    #[test]
    fn rebind_from_none_registers_without_unregistering() {
        let expected = parse_hotkey("Ctrl+F10").expect("hotkey should parse");
        let mut current = None;
        let mut registered = Vec::new();
        let mut unregister_calls = 0usize;

        let result = rebind(
            &mut current,
            "  Ctrl+F10  ",
            |hk| {
                registered.push(hk);
                Ok(())
            },
            |_| {
                unregister_calls += 1;
                Ok(())
            },
        );

        assert_eq!(result, Ok(expected));
        assert_eq!(current, Some(expected));
        assert_eq!(registered, vec![expected]);
        assert_eq!(unregister_calls, 0);
    }

    #[test]
    fn rebind_to_equivalent_hotkey_is_a_noop() {
        let old = parse_hotkey("Ctrl+F10").expect("old hotkey should parse");
        let mut current = Some(old);
        let mut register_calls = 0usize;
        let mut unregister_calls = 0usize;

        let result = rebind(
            &mut current,
            "ctrl + f10",
            |_| {
                register_calls += 1;
                Ok(())
            },
            |_| {
                unregister_calls += 1;
                Ok(())
            },
        );

        assert_eq!(result, Ok(old));
        assert_eq!(current, Some(old));
        assert_eq!(register_calls, 0);
        assert_eq!(unregister_calls, 0);
    }

    #[test]
    fn dispatch_hotkey_event_sends_save_only_on_pressed() {
        let (tx, rx) = mpsc::channel();
        let hotkey = parse_hotkey(DEFAULT_HOTKEY).expect("default hotkey should parse");

        dispatch_hotkey_event(
            GlobalHotKeyEvent {
                id: hotkey.id(),
                state: HotKeyState::Released,
            },
            &tx,
        );
        assert!(rx.try_recv().is_err());

        dispatch_hotkey_event(
            GlobalHotKeyEvent {
                id: hotkey.id(),
                state: HotKeyState::Pressed,
            },
            &tx,
        );
        assert_eq!(rx.try_recv(), Ok(Command::Save));
        assert!(rx.try_recv().is_err());
    }
}
