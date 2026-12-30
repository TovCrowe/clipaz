use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;

use eframe::egui;

use crate::engine::{Command, State, Status};
#[cfg(target_os = "windows")]
use crate::hotkey::HotkeyController;
#[cfg(target_os = "linux")]
use crate::hotkey_linux::{HotkeyHandle, LinuxHotkeyStatus};
use crate::settings::{
    BITRATE_MBPS_RANGE, DURATION_SECS_RANGE, FPS_RANGE, MONITOR_RANGE, Settings,
};

/// Application window title and persistence identifier.
pub const WINDOW_TITLE: &str = "clipaz";

/// Key under which [`Settings`] are stored in [`eframe::Storage`].
pub const SETTINGS_STORAGE_KEY: &str = "settings";

const SHOW_WINDOWS_CAPTURE_FIELDS: bool = !cfg!(target_os = "linux");

const COLOR_RECORDING: egui::Color32 = egui::Color32::from_rgb(0x3f, 0xb9, 0x50);
const COLOR_PENDING: egui::Color32 = egui::Color32::from_rgb(0xd2, 0x99, 0x22);
const COLOR_FAILED: egui::Color32 = egui::Color32::from_rgb(0xf8, 0x51, 0x49);
const COLOR_STOPPED: egui::Color32 = egui::Color32::from_rgb(0x8b, 0x94, 0x9e);

/// Loads persisted [`Settings`] from `eframe` storage.
///
/// Returns [`Settings::default`] if storage is unavailable, the key is missing,
/// or the stored data is unreadable. Partial records use defaults for missing
/// fields and clamp out-of-range values automatically via [`Settings`]'s
/// `Deserialize` implementation.
pub fn load_settings(storage: Option<&dyn eframe::Storage>) -> Settings {
    storage
        .and_then(|s| eframe::get_value::<Settings>(s, SETTINGS_STORAGE_KEY))
        .unwrap_or_default()
}

/// Persists clamped [`Settings`] into `eframe` storage.
pub fn save_settings(storage: &mut dyn eframe::Storage, settings: &Settings) {
    eframe::set_value(storage, SETTINGS_STORAGE_KEY, &settings.clone().clamped());
}

/// Builds the default [`eframe::NativeOptions`] for the `clipaz` window.
pub fn native_options() -> eframe::NativeOptions {
    eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(WINDOW_TITLE)
            .with_app_id(WINDOW_TITLE)
            .with_inner_size([390.0, 330.0])
            .with_min_inner_size([340.0, 310.0]),
        persist_window: true,
        run_and_return: true,
        ..eframe::NativeOptions::default()
    }
}

/// Main `eframe` window displaying live capture status, save action, and settings.
///
/// The UI thread never blocks on capture, FFmpeg, or saving; it only sends
/// [`Command`]s to the background engine thread and renders snapshots of [`Status`].
pub struct ClipazGui {
    engine_tx: mpsc::Sender<Command>,
    shared_status: Arc<Mutex<Status>>,
    applied_settings: Settings,
    draft_settings: Settings,
    close_requested: Arc<AtomicBool>,
    folder_picker_rx: Option<mpsc::Receiver<Option<PathBuf>>>,
    #[cfg(target_os = "windows")]
    hotkey_controller: Option<HotkeyController>,
    hotkey_error: Option<String>,
    #[cfg(target_os = "linux")]
    portal_hotkey: HotkeyHandle,
}

impl ClipazGui {
    /// Creates the GUI from `eframe`'s [`CreationContext`], restores persisted
    /// [`Settings`], registers the global hotkey on Windows, and immediately
    /// instructs the engine to start recording.
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        engine_tx: mpsc::Sender<Command>,
        shared_status: Arc<Mutex<Status>>,
        close_requested: Arc<AtomicBool>,
        #[cfg(target_os = "linux")] portal_hotkey: HotkeyHandle,
    ) -> Self {
        let settings = load_settings(cc.storage);
        #[cfg(target_os = "windows")]
        let (hotkey_controller, hotkey_error) = match HotkeyController::new() {
            Ok(mut controller) => match controller.rebind(&settings.hotkey) {
                Ok(()) => (Some(controller), None),
                Err(err) => (Some(controller), Some(err)),
            },
            Err(err) => (None, Some(err)),
        };
        #[cfg(not(target_os = "windows"))]
        let hotkey_error = None;

        if !close_requested.load(Ordering::Acquire) {
            let _ = engine_tx.send(Command::Start(settings.clone()));
        }

        Self {
            engine_tx,
            shared_status,
            applied_settings: settings.clone(),
            draft_settings: settings,
            close_requested,
            folder_picker_rx: None,
            #[cfg(target_os = "windows")]
            hotkey_controller,
            hotkey_error,
            #[cfg(target_os = "linux")]
            portal_hotkey,
        }
    }

    fn needs_hotkey_rebind(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            !self
                .hotkey_controller
                .as_ref()
                .is_some_and(HotkeyController::is_registered)
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }

    fn poll_folder_picker(&mut self) {
        if let Some(rx) = self.folder_picker_rx.as_ref() {
            match rx.try_recv() {
                Ok(Some(picked)) => {
                    self.draft_settings.output_dir = picked;
                    self.folder_picker_rx = None;
                }
                Ok(None) | Err(mpsc::TryRecvError::Disconnected) => {
                    self.folder_picker_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
    }

    fn current_status(&self) -> Status {
        self.shared_status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn send_command(&self, cmd: Command) {
        let _ = self.engine_tx.send(cmd);
    }

    fn render_header(&self, ui: &mut egui::Ui, status: &Status) {
        let (dot_color, status_text) = status_presentation(&status.state);
        let can_start = matches!(status.state, State::Stopped | State::Failed(_));
        let toggle_label = if can_start { "Start" } else { "Stop" };
        let buffered_text = format_buffered_bytes(status.buffered_bytes);

        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button(toggle_label).clicked() {
                    if can_start {
                        self.send_command(Command::Start(self.applied_settings.clone()));
                    } else {
                        self.send_command(Command::Stop);
                    }
                }

                ui.label(egui::RichText::new(buffered_text).weak());

                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new("●").color(dot_color));
                    let preview = truncate_error_preview(&status_text);
                    let response = ui.add(egui::Label::new(&preview).wrap());
                    if preview != status_text.trim() {
                        response.on_hover_text(&status_text);
                    }
                });
            });
        });
    }

    fn render_save_section(&self, ui: &mut egui::Ui, status: &Status) {
        let can_save = status.buffered_bytes > 0;
        let save_button =
            egui::Button::new("Save clip").min_size(egui::vec2(ui.available_width(), 32.0));
        if ui.add_enabled(can_save, save_button).clicked() {
            self.send_command(Command::Save);
        }

        ui.add_space(4.0);

        match &status.last_save {
            Some(Ok(path)) => {
                let label = format_saved_clip(path);
                ui.add(egui::Label::new(label).wrap())
                    .on_hover_text(path.display().to_string());
            }
            Some(Err(err)) => {
                let preview = truncate_error_preview(err);
                let response = ui.add(
                    egui::Label::new(egui::RichText::new(&preview).color(COLOR_FAILED)).wrap(),
                );
                if preview != err.trim() {
                    response.on_hover_text(err);
                }
            }
            None => {
                ui.label("");
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn render_portal_hotkey(&self, ui: &mut egui::Ui) {
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.label("Hotkey");
            match self.portal_hotkey.status() {
                LinuxHotkeyStatus::Binding => {
                    ui.label(egui::RichText::new("Waiting for the desktop…").weak());
                }
                LinuxHotkeyStatus::Bound {
                    trigger,
                    can_configure,
                    configure_error,
                } => {
                    ui.label(trigger.as_deref().unwrap_or("Not set"));
                    if can_configure {
                        if ui.button("Configure…").clicked() {
                            self.portal_hotkey.request_configure();
                        }
                    } else {
                        ui.label(egui::RichText::new("(change it in System Settings)").weak());
                    }
                    if let Some(err) = configure_error {
                        ui.label(
                            egui::RichText::new("Could not open shortcut settings")
                                .color(COLOR_FAILED),
                        )
                        .on_hover_text(err);
                    }
                }
                LinuxHotkeyStatus::Unavailable(reason) => {
                    ui.label(
                        egui::RichText::new("Unavailable, use: pkill -USR1 clipaz")
                            .color(COLOR_PENDING),
                    )
                    .on_hover_text(reason);
                }
            }
        });
    }

    fn render_settings(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        egui::Grid::new("clipaz_settings_grid")
            .num_columns(4)
            .spacing([12.0, 8.0])
            .show(ui, |ui| {
                ui.label("Length");
                ui.add(
                    egui::DragValue::new(&mut self.draft_settings.duration_secs)
                        .range(DURATION_SECS_RANGE)
                        .suffix(" s"),
                );

                ui.label("FPS");
                ui.add(egui::DragValue::new(&mut self.draft_settings.fps).range(FPS_RANGE));
                ui.end_row();

                ui.label("Quality");
                ui.add(
                    egui::DragValue::new(&mut self.draft_settings.bitrate_mbps)
                        .range(BITRATE_MBPS_RANGE)
                        .suffix(" Mbps"),
                );

                if SHOW_WINDOWS_CAPTURE_FIELDS {
                    ui.label("Monitor");
                    ui.add(
                        egui::DragValue::new(&mut self.draft_settings.monitor).range(MONITOR_RANGE),
                    );
                }
                ui.end_row();
            });

        if SHOW_WINDOWS_CAPTURE_FIELDS {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label("Hotkey");
                let hotkey_response = ui.add(
                    egui::TextEdit::singleline(&mut self.draft_settings.hotkey)
                        .desired_width(140.0),
                );
                if hotkey_response.changed() && !self.needs_hotkey_rebind() {
                    self.hotkey_error = None;
                }
                if let Some(err) = &self.hotkey_error {
                    let preview = truncate_error_preview(err);
                    let response = ui.add(
                        egui::Label::new(egui::RichText::new(&preview).color(COLOR_FAILED)).wrap(),
                    );
                    if preview != err.trim() {
                        response.on_hover_text(err);
                    }
                }
            });
        }

        #[cfg(target_os = "linux")]
        self.render_portal_hotkey(ui);

        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.label("Folder");
            let folder_display = self.draft_settings.output_dir.display().to_string();
            ui.add(egui::Label::new(egui::RichText::new(&folder_display).weak()).wrap())
                .on_hover_text(folder_display);
        });

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let picker_open = self.folder_picker_rx.is_some();
            if ui
                .add_enabled(!picker_open, egui::Button::new("Change…"))
                .clicked()
            {
                let mut dialog = rfd::FileDialog::new().set_parent(&*frame);
                if self.draft_settings.output_dir.is_dir() {
                    dialog = dialog.set_directory(&self.draft_settings.output_dir);
                }
                let (tx, rx) = mpsc::channel();
                let ctx = ui.ctx().clone();
                if thread::Builder::new()
                    .name("clipaz-folder-picker".to_string())
                    .spawn(move || {
                        let picked = dialog.pick_folder();
                        let _ = tx.send(picked);
                        ctx.request_repaint();
                    })
                    .is_ok()
                {
                    self.folder_picker_rx = Some(rx);
                }
            }

            if ui.button("Open").clicked() {
                open_folder(self.applied_settings.output_dir.clone());
            }

            let has_changes =
                self.draft_settings != self.applied_settings || self.needs_hotkey_rebind();
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(has_changes, egui::Button::new("Apply"))
                    .clicked()
                {
                    let outcome = {
                        #[cfg(target_os = "windows")]
                        let rebind = |hk: &str| rebind_controller(&mut self.hotkey_controller, hk);
                        #[cfg(not(target_os = "windows"))]
                        let rebind = |_hk: &str| Ok(());
                        apply_settings_update(
                            &mut self.applied_settings,
                            &mut self.draft_settings,
                            rebind,
                        )
                    };
                    self.hotkey_error = outcome.hotkey_error;
                    if let Some(storage) = frame.storage_mut() {
                        save_settings(storage, &self.applied_settings);
                        storage.flush();
                    }
                    if let Some(next) = outcome.restart_with {
                        self.send_command(Command::Start(next));
                    }
                }
            });
        });
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ApplyOutcome {
    restart_with: Option<Settings>,
    hotkey_error: Option<String>,
}

fn apply_settings_update<F>(
    applied: &mut Settings,
    draft: &mut Settings,
    rebind_hotkey: F,
) -> ApplyOutcome
where
    F: FnOnce(&str) -> Result<(), String>,
{
    let mut next = draft.clone().clamped();
    let trimmed_hotkey = next.hotkey.trim().to_string();

    let hotkey_error = match rebind_hotkey(&trimmed_hotkey) {
        Ok(()) => {
            next.hotkey = trimmed_hotkey;
            *draft = next.clone();
            None
        }
        Err(err) => {
            // Keep the old hotkey in applied/persisted settings while preserving
            // what the user typed in the draft text box beside the error message.
            let typed_hotkey = draft.hotkey.clone();
            next.hotkey = applied.hotkey.clone();
            *draft = next.clone();
            draft.hotkey = typed_hotkey;
            Some(err)
        }
    };

    let needs_restart = capture_settings_differ(applied, &next);
    *applied = next.clone();
    let restart_with = needs_restart.then_some(next);

    ApplyOutcome {
        restart_with,
        hotkey_error,
    }
}

fn capture_settings_differ(a: &Settings, b: &Settings) -> bool {
    let Settings {
        duration_secs,
        fps,
        bitrate_mbps,
        monitor,
        output_dir,
        hotkey: _,
    } = a;
    *duration_secs != b.duration_secs
        || *fps != b.fps
        || *bitrate_mbps != b.bitrate_mbps
        || *monitor != b.monitor
        || *output_dir != b.output_dir
}

#[cfg(target_os = "windows")]
fn rebind_controller(
    controller: &mut Option<HotkeyController>,
    hotkey: &str,
) -> Result<(), String> {
    let ctrl = match controller {
        Some(ctrl) => ctrl,
        None => controller.insert(HotkeyController::new()?),
    };
    ctrl.rebind(hotkey)
}

impl eframe::App for ClipazGui {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_folder_picker();
        if self.close_requested.load(Ordering::Acquire) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        self.poll_folder_picker();
        let status = self.current_status();

        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 8.0;
                    self.render_header(ui, &status);
                    ui.add_space(4.0);
                    self.render_save_section(ui, &status);
                    ui.separator();
                    self.render_settings(ui, frame);
                });
        });
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        save_settings(storage, &self.applied_settings);
    }
}

fn status_presentation(state: &State) -> (egui::Color32, String) {
    match state {
        State::Stopped => (COLOR_STOPPED, "Stopped".to_string()),
        State::Starting => (COLOR_PENDING, "Starting…".to_string()),
        State::Recording => (COLOR_RECORDING, "Recording".to_string()),
        State::Reconnecting(reason) => {
            let trimmed = reason.trim();
            let text = if trimmed.is_empty() {
                "Reconnecting…".to_string()
            } else {
                format!("Reconnecting: {trimmed}")
            };
            (COLOR_PENDING, text)
        }
        State::Failed(reason) => {
            let trimmed = reason.trim();
            let text = if trimmed.is_empty() {
                "Failed".to_string()
            } else {
                trimmed.to_string()
            };
            (COLOR_FAILED, text)
        }
    }
}

fn format_buffered_bytes(bytes: usize) -> String {
    const BYTES_PER_MIB: f64 = 1024.0 * 1024.0;
    if bytes == 0 {
        return "0 MB".to_string();
    }
    let mib = bytes as f64 / BYTES_PER_MIB;
    if mib < 0.1 {
        "< 0.1 MB".to_string()
    } else if mib < 1.0 {
        format!("{mib:.1} MB")
    } else {
        format!("{mib:.0} MB")
    }
}

fn format_saved_clip(path: &Path) -> String {
    let display = path
        .file_name()
        .and_then(|name| name.to_str())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| path.display().to_string());
    format!("Saved {display}")
}

fn truncate_error_preview(err: &str) -> String {
    const MAX_PREVIEW_LINES: usize = 2;
    const MAX_PREVIEW_CHARS: usize = 180;

    let trimmed = err.trim();
    let mut out = String::new();
    let mut char_count = 0usize;
    let mut truncated = false;

    for (idx, line) in trimmed.lines().enumerate() {
        if idx >= MAX_PREVIEW_LINES {
            truncated = true;
            break;
        }
        if idx > 0 {
            if char_count >= MAX_PREVIEW_CHARS {
                truncated = true;
                break;
            }
            out.push('\n');
            char_count += 1;
        }
        for ch in line.chars() {
            if char_count >= MAX_PREVIEW_CHARS {
                truncated = true;
                break;
            }
            out.push(ch);
            char_count += 1;
        }
        if truncated {
            break;
        }
    }

    if truncated {
        out.push('…');
    }
    out
}

/// Opens `dir` in the platform file manager on a detached thread so the UI
/// never blocks and Unix child processes are always reaped.
fn open_folder(dir: PathBuf) {
    let _ = thread::Builder::new()
        .name("clipaz-open-folder".to_string())
        .spawn(move || {
            let dir = if dir.is_relative() {
                std::env::current_dir()
                    .map(|cwd| cwd.join(&dir))
                    .unwrap_or(dir)
            } else {
                dir
            };
            let _ = fs::create_dir_all(&dir);
            let program = if cfg!(target_os = "windows") {
                "explorer"
            } else if cfg!(target_os = "macos") {
                "open"
            } else {
                "xdg-open"
            };
            let mut cmd = ProcessCommand::new(program);
            cmd.arg(&dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            crate::hide_console_window(&mut cmd);
            let _ = cmd.status();
        });
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;

    use eframe::Storage;

    use super::*;

    #[derive(Default)]
    struct MemoryStorage(HashMap<String, String>);

    impl eframe::Storage for MemoryStorage {
        fn get_string(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }

        fn set_string(&mut self, key: &str, value: String) {
            self.0.insert(key.to_owned(), value);
        }

        fn remove_string(&mut self, key: &str) {
            self.0.remove(key);
        }

        fn flush(&mut self) {}
    }

    #[test]
    fn settings_survive_a_round_trip() {
        let mut storage = MemoryStorage::default();
        let expected = Settings {
            duration_secs: 45,
            fps: 120,
            bitrate_mbps: 25,
            monitor: 2,
            output_dir: PathBuf::from("/tmp/clipaz_custom_clips"),
            hotkey: "Ctrl+Shift+F9".to_string(),
        };

        save_settings(&mut storage, &expected);
        let loaded = load_settings(Some(&storage));

        assert_eq!(loaded, expected);
    }

    #[test]
    fn missing_settings_fields_use_defaults() {
        let defaults = Settings::default();

        // Missing storage and empty storage both yield defaults.
        assert_eq!(load_settings(None), defaults);
        let mut storage = MemoryStorage::default();
        assert_eq!(load_settings(Some(&storage)), defaults);

        // Partial RON record keeps provided fields and fills omitted ones with defaults.
        storage.set_string(
            SETTINGS_STORAGE_KEY,
            "(duration_secs: 75, bitrate_mbps: 20)".to_string(),
        );
        let partial = load_settings(Some(&storage));
        assert_eq!(partial.duration_secs, 75);
        assert_eq!(partial.bitrate_mbps, 20);
        assert_eq!(partial.fps, defaults.fps);
        assert_eq!(partial.monitor, defaults.monitor);
        assert_eq!(partial.output_dir, defaults.output_dir);
        assert_eq!(partial.hotkey, defaults.hotkey);

        // Empty struct record uses defaults for every field.
        storage.set_string(SETTINGS_STORAGE_KEY, "()".to_string());
        assert_eq!(load_settings(Some(&storage)), defaults);

        // Corrupt / unreadable data falls back cleanly to defaults.
        storage.set_string(SETTINGS_STORAGE_KEY, "(((not valid ron".to_string());
        assert_eq!(load_settings(Some(&storage)), defaults);
    }

    #[test]
    fn truncate_error_preview_bounds_long_and_multiline_errors() {
        assert_eq!(truncate_error_preview("  short error  "), "short error");
        assert_eq!(truncate_error_preview("line 1\nline 2"), "line 1\nline 2");
        assert_eq!(
            truncate_error_preview("line 1\nline 2\nline 3\nline 4"),
            "line 1\nline 2…"
        );

        let long_unicode = "é".repeat(300);
        let preview = truncate_error_preview(&long_unicode);
        assert!(preview.ends_with('…'));
        assert!(preview.chars().count() <= 181);
    }

    #[test]
    fn apply_updates_all_settings_and_trims_hotkey_when_rebind_succeeds() {
        let mut applied = Settings::default();
        let mut draft = Settings {
            duration_secs: 60,
            hotkey: "  Ctrl+Shift+F9  ".to_string(),
            ..applied.clone()
        };

        let mut received_hotkey = None;
        let outcome = apply_settings_update(&mut applied, &mut draft, |hk| {
            received_hotkey = Some(hk.to_string());
            Ok(())
        });

        assert_eq!(received_hotkey.as_deref(), Some("Ctrl+Shift+F9"));
        assert_eq!(outcome.hotkey_error, None);
        assert_eq!(outcome.restart_with.as_ref(), Some(&applied));
        assert_eq!(applied.duration_secs, 60);
        assert_eq!(applied.hotkey, "Ctrl+Shift+F9");
        assert_eq!(draft, applied);
    }

    #[test]
    fn apply_keeps_old_hotkey_but_applies_other_changes_when_rebind_fails() {
        let mut applied = Settings::default();
        let mut draft = Settings {
            duration_secs: 90,
            fps: 120,
            hotkey: "Alt+F10".to_string(),
            ..applied.clone()
        };

        let outcome = apply_settings_update(&mut applied, &mut draft, |_| {
            Err("\"Alt+F10\" is already in use".to_string())
        });

        assert_eq!(
            outcome.hotkey_error,
            Some("\"Alt+F10\" is already in use".to_string())
        );
        assert_eq!(applied.duration_secs, 90);
        assert_eq!(applied.fps, 120);
        assert_eq!(applied.hotkey, "Ctrl+F10");
        assert_eq!(outcome.restart_with.as_ref(), Some(&applied));
        // Draft keeps the typed hotkey beside the error while syncing applied fields.
        assert_eq!(draft.duration_secs, 90);
        assert_eq!(draft.fps, 120);
        assert_eq!(draft.hotkey, "Alt+F10");
    }

    #[test]
    fn apply_restarts_capture_when_any_single_capture_setting_changes() {
        let base = Settings::default();
        let drafts = [
            Settings {
                duration_secs: base.duration_secs + 1,
                ..base.clone()
            },
            Settings {
                fps: base.fps + 1,
                ..base.clone()
            },
            Settings {
                bitrate_mbps: base.bitrate_mbps + 1,
                ..base.clone()
            },
            Settings {
                monitor: base.monitor + 1,
                ..base.clone()
            },
            Settings {
                output_dir: base.output_dir.join("other"),
                ..base.clone()
            },
        ];

        for changed in drafts {
            let mut applied = base.clone();
            let mut draft = changed.clone();
            let outcome = apply_settings_update(&mut applied, &mut draft, |_| Ok(()));
            assert_eq!(outcome.restart_with, Some(changed));
        }
    }

    #[test]
    fn apply_does_not_restart_capture_when_only_failed_hotkey_changed() {
        let mut applied = Settings::default();
        let mut draft = Settings {
            hotkey: "NotAKey".to_string(),
            ..applied.clone()
        };

        let outcome = apply_settings_update(&mut applied, &mut draft, |_| {
            Err("Unknown key \"NotAKey\"".to_string())
        });

        assert_eq!(
            outcome.hotkey_error,
            Some("Unknown key \"NotAKey\"".to_string())
        );
        assert_eq!(outcome.restart_with, None);
        assert_eq!(applied.hotkey, "Ctrl+F10");
        assert_eq!(draft.hotkey, "NotAKey");
    }

    #[test]
    fn apply_updates_hotkey_without_restarting_capture_when_only_hotkey_changed() {
        let mut applied = Settings::default();
        let mut draft = Settings {
            hotkey: "  Ctrl+Shift+F9  ".to_string(),
            ..applied.clone()
        };

        let mut received_hotkey = None;
        let outcome = apply_settings_update(&mut applied, &mut draft, |hk| {
            received_hotkey = Some(hk.to_string());
            Ok(())
        });

        assert_eq!(received_hotkey.as_deref(), Some("Ctrl+Shift+F9"));
        assert_eq!(outcome.hotkey_error, None);
        assert_eq!(outcome.restart_with, None);
        assert_eq!(applied.hotkey, "Ctrl+Shift+F9");
        assert_eq!(draft, applied);
    }

    #[test]
    fn apply_does_not_restart_capture_when_rebind_succeeds_with_unchanged_settings() {
        let mut applied = Settings::default();
        let mut draft = applied.clone();

        let mut rebind_calls = 0usize;
        let outcome = apply_settings_update(&mut applied, &mut draft, |hk| {
            rebind_calls += 1;
            assert_eq!(hk, "Ctrl+F10");
            Ok(())
        });

        assert_eq!(rebind_calls, 1);
        assert_eq!(outcome.hotkey_error, None);
        assert_eq!(outcome.restart_with, None);
        assert_eq!(draft, applied);
    }
}
