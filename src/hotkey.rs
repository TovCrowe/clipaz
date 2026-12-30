use std::sync::mpsc;

use global_hotkey::hotkey::{Code, HotKey, HotKeyParseError, Modifiers};
use global_hotkey::{
    Error as GlobalHotKeyError, GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
};

use crate::engine::Command;

/// Parses a user-entered hotkey chord (such as `"Ctrl+F10"`) into a [`HotKey`].
///
/// Leading and trailing whitespace is ignored. Ordinary typing keys require
/// `Ctrl`, `Alt`, or `Win` (`Shift` alone is not enough) so clipaz does not
/// intercept everyday typing system-wide; standalone non-typing keys such as
/// `F1`–`F24`, `PrintScreen`, `ScrollLock`, and `Pause` are allowed without a
/// modifier. The Windows key may be written as `Win` or `Windows` as well as the
/// names `global-hotkey` knows (such as `Super`). Empty strings and invalid chords return a short human-readable
/// error suitable for display beside the Hotkey field.
pub fn parse_hotkey(input: &str) -> Result<HotKey, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("Hotkey cannot be empty".to_string());
    }

    let hotkey = normalize_win_modifier(trimmed)
        .parse::<HotKey>()
        .map_err(|err| format_parse_error(&err, trimmed))?;

    if !has_non_shift_modifier(hotkey.mods) && !is_standalone_hotkey_key(hotkey.key) {
        return Err("Add Ctrl, Alt, or Win (or use a function key like F9)".to_string());
    }

    Ok(hotkey)
}

/// Rewrites `Win` and `Windows` tokens to `Super`, the name `global-hotkey` parses.
fn normalize_win_modifier(chord: &str) -> String {
    chord
        .split('+')
        .map(|token| {
            let name = token.trim();
            if name.eq_ignore_ascii_case("win") || name.eq_ignore_ascii_case("windows") {
                "Super"
            } else {
                token
            }
        })
        .collect::<Vec<_>>()
        .join("+")
}

fn has_non_shift_modifier(mods: Modifiers) -> bool {
    mods.intersects(Modifiers::CONTROL | Modifiers::ALT | Modifiers::META)
}

fn is_standalone_hotkey_key(code: Code) -> bool {
    matches!(
        code,
        Code::F1
            | Code::F2
            | Code::F3
            | Code::F4
            | Code::F5
            | Code::F6
            | Code::F7
            | Code::F8
            | Code::F9
            | Code::F10
            | Code::F11
            | Code::F12
            | Code::F13
            | Code::F14
            | Code::F15
            | Code::F16
            | Code::F17
            | Code::F18
            | Code::F19
            | Code::F20
            | Code::F21
            | Code::F22
            | Code::F23
            | Code::F24
            | Code::PrintScreen
            | Code::ScrollLock
            | Code::Pause
    )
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
) -> Result<(), String>
where
    R: FnMut(HotKey) -> Result<(), String>,
    U: FnMut(HotKey) -> Result<(), String>,
{
    let next = parse_hotkey(new_hotkey)?;
    if *current == Some(next) {
        return Ok(());
    }

    register(next)?;
    if let Some(old) = current.replace(next) {
        let _ = unregister(old);
    }
    Ok(())
}

/// Installs the process-wide `global-hotkey` event handler that sends
/// [`Command::Save`] straight to the capture engine on key press, bypassing UI
/// rendering so saves work while minimized or behind fullscreen games.
///
/// Only [`HotKeyState::Pressed`] events trigger a save; releases are ignored.
///
/// Because `global-hotkey` stores the handler in a process-wide `OnceCell`,
/// only the first call in a process takes effect and subsequent calls are
/// silently ignored.
pub fn install_event_handler(engine_tx: mpsc::Sender<Command>) {
    GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
        dispatch_hotkey_event(event, &engine_tx);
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
    pub fn rebind(&mut self, new_hotkey: &str) -> Result<(), String> {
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
    use std::io;
    use std::sync::mpsc;

    use global_hotkey::hotkey::{Code, HotKey, Modifiers};
    use global_hotkey::{Error as GlobalHotKeyError, GlobalHotKeyEvent, HotKeyState};

    use crate::engine::Command;
    use crate::settings::DEFAULT_HOTKEY;

    use super::{dispatch_hotkey_event, format_register_error, parse_hotkey, rebind};

    #[test]
    fn default_hotkey_is_valid() {
        let parsed = parse_hotkey(DEFAULT_HOTKEY).expect("default hotkey should parse");
        assert_eq!(parsed, HotKey::new(Some(Modifiers::CONTROL), Code::F10));
    }

    #[test]
    fn parse_hotkey_rejects_unmodified_or_shift_only_typing_keys() {
        for unsafe_key in ["S", "Shift+S", "Space", "Enter", "Shift+Space"] {
            assert!(
                parse_hotkey(unsafe_key).is_err(),
                "hotkey {unsafe_key:?} should require Ctrl, Alt, or Win"
            );
        }
    }

    #[test]
    fn parse_hotkey_accepts_function_keys_and_modified_typing_keys() {
        assert_eq!(
            parse_hotkey("F9").expect("F9 should parse"),
            HotKey::new(None, Code::F9)
        );
        assert_eq!(
            parse_hotkey("Shift+F9").expect("Shift+F9 should parse"),
            HotKey::new(Some(Modifiers::SHIFT), Code::F9)
        );
        assert_eq!(
            parse_hotkey("PrintScreen").expect("PrintScreen should parse"),
            HotKey::new(None, Code::PrintScreen)
        );
        assert_eq!(
            parse_hotkey("Ctrl+S").expect("Ctrl+S should parse"),
            HotKey::new(Some(Modifiers::CONTROL), Code::KeyS)
        );
        assert_eq!(
            parse_hotkey("Alt+S").expect("Alt+S should parse"),
            HotKey::new(Some(Modifiers::ALT), Code::KeyS)
        );
        assert_eq!(
            parse_hotkey("Super+S").expect("Super+S should parse"),
            HotKey::new(Some(Modifiers::META), Code::KeyS)
        );
    }

    #[test]
    fn parse_hotkey_accepts_win_and_windows_as_the_super_modifier() {
        let expected = parse_hotkey("Super+S").expect("Super+S should parse");
        for chord in ["Win+S", "win+s", "WINDOWS+S", " Win + S "] {
            assert_eq!(parse_hotkey(chord), Ok(expected), "chord {chord:?}");
        }
        assert_eq!(
            parse_hotkey("Ctrl+Win+F9").expect("Ctrl+Win+F9 should parse"),
            HotKey::new(Some(Modifiers::CONTROL | Modifiers::META), Code::F9)
        );
    }

    #[test]
    fn format_register_error_reports_already_in_use_and_os_errors() {
        let hotkey = parse_hotkey("Alt+F10").expect("hotkey should parse");
        assert_eq!(
            format_register_error(&GlobalHotKeyError::AlreadyRegistered(hotkey), "Alt+F10"),
            "\"Alt+F10\" is already in use"
        );
        assert_eq!(
            format_register_error(
                &GlobalHotKeyError::FailedToRegister("denied".to_string()),
                "Alt+F10",
            ),
            "Could not register \"Alt+F10\": denied"
        );
        assert_eq!(
            format_register_error(
                &GlobalHotKeyError::OsError(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "access denied",
                )),
                "Alt+F10",
            ),
            "Could not register \"Alt+F10\": access denied"
        );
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

        assert_eq!(result, Ok(()));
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

        for invalid in ["NotAKey", "", "   ", "Ctrl+", "Ctrl+Shift", "S", "Shift+S"] {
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

        assert_eq!(result, Ok(()));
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

        assert_eq!(result, Ok(()));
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
