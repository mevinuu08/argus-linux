//! What the interface asks of the desktop around it, on Linux.
//!
//! The main window is an ordinary one: closing it ends Argus. The tray icon,
//! the taskbar and desktop monitors and the global shortcut belong to the
//! Windows shell and have no counterpart that works alike on every Linux
//! desktop, Wayland above all, so they are left out (their settings are not
//! offered either) and the functions about them say that nothing shows.
use crate::{
    native_runtime::{Host, HostEvent, NativeWindow, RestoredInfo},
    sampler::{Control, WindowState},
    settings::{Gap, Settings, TaskbarMonitor, TaskbarPlace, Theme, Thresholds, ValueFormat},
};
use std::{
    process::{Command, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

pub(crate) use crate::tray_anchor::Anchor;
pub(crate) use argus_view_logic::taskbar_layout::{
    Group as TaskbarGroup, Look as TaskbarLook, Target as TaskbarTarget,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct WindowHandle;

impl WindowHandle {
    pub(crate) fn raw(self) -> isize {
        0
    }
}

// ---- The main window ----

/// Brings the main window to the front. The window system decides whether a
/// program may do so; where it does not, it marks the window as wanting
/// attention.
pub fn show_main(app: &Host) {
    app.emit(HostEvent::Activate);
}

pub fn show_main_at_page(app: &Host) {
    show_main(app);
}

pub(crate) fn show_task_manager(app: &Host, _fade: bool) {
    show_main(app);
}

/// There is no tray to bring a hidden window back from: it stays.
pub fn hide_main(_window: &NativeWindow) {}

/// Opens a page, a folder or a file with the program the desktop has for it.
pub fn open_url(url: &str) -> Result<(), String> {
    let mut child = Command::new("xdg-open")
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| argus_core::os_message::io_error(&e))?;
    // Waited for, or it would stay in the process list as a zombie.
    let _ = std::thread::Builder::new()
        .name("argus-open".into())
        .spawn(move || child.wait());
    Ok(())
}

// ---- In sight or not ----

/// Since when nothing of the window is in sight: minimized, on another
/// workspace, fully covered, or behind the lock screen.
static OUT_OF_SIGHT: Mutex<Option<Instant>> = Mutex::new(None);

pub(crate) fn in_sight() -> bool {
    OUT_OF_SIGHT.lock().unwrap().is_none()
}

pub fn sampling_state(_hwnd: isize) -> WindowState {
    if in_sight() {
        WindowState::Shown
    } else {
        WindowState::Minimized
    }
}

/// The window system says whether anything of the window is to be seen. Out of
/// sight, Argus samples at the background interval; back, it does so at once.
pub(crate) fn sight_changed(app: &Host, visible: bool) {
    let away = {
        let mut since = OUT_OF_SIGHT.lock().unwrap();
        if since.is_none() == visible {
            return;
        }
        std::mem::replace(&mut *since, (!visible).then(Instant::now))
    };
    let Some(away) = away else {
        return;
    };
    app.app().sampler.send(Control::Refresh);
    app.emit(HostEvent::Restored(RestoredInfo {
        from: "minimized".into(),
        away_ms: away.elapsed().as_millis() as u64,
        // A window that was only covered is no return worth a notice.
        background_interval_ms: None,
        first_show: Some(false),
        page_asked: false,
    }));
}

// ---- Light or dark ----

/// What the desktop last said: 0 not asked yet, 1 light, 2 dark.
static SYSTEM_DARK: AtomicU8 = AtomicU8::new(0);

pub fn dark(theme: Theme) -> bool {
    match theme {
        Theme::Light => false,
        Theme::Dark => true,
        Theme::System => match SYSTEM_DARK.load(Ordering::Relaxed) {
            0 => {
                let dark = ask_desktop();
                SYSTEM_DARK.store(1 + u8::from(dark), Ordering::Relaxed);
                dark
            }
            said => said == 2,
        },
    }
}

/// The desktop changed between light and dark.
pub(crate) fn system_theme_changed(app: &Host, dark: bool) {
    let said = 1 + u8::from(dark);
    if SYSTEM_DARK.swap(said, Ordering::Relaxed) != said
        && app.settings().get().theme == Theme::System
    {
        app.emit(HostEvent::ThemeChanged { dark });
    }
}

/// The colour scheme before the window has heard of it. A desktop without
/// this setting is taken for a light one.
fn ask_desktop() -> bool {
    Command::new("gsettings")
        .args(["get", "org.gnome.desktop.interface", "color-scheme"])
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).contains("prefer-dark"))
}

pub fn apply_theme(app: &Host, theme: Theme) {
    app.emit(HostEvent::ThemeChanged { dark: dark(theme) });
}

pub fn apply_language(app: &Host) {
    app.emit(HostEvent::LanguageChanged);
}

/// GNOME's "Reduce animation" switch, read once.
pub fn animations_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        Command::new("gsettings")
            .args(["get", "org.gnome.desktop.interface", "enable-animations"])
            .stderr(Stdio::null())
            .output()
            .map_or(true, |out| {
                !String::from_utf8_lossy(&out.stdout).contains("false")
            })
    })
}

// ---- Notifications ----

/// A desktop notification, through the program every desktop has for it.
pub fn notify_update(title: &str, body: &str) {
    let sent = Command::new("notify-send")
        .args(["--app-name=Argus", "--icon=dev.argus.taskmanager", "--"])
        .args([title, body])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Ok(mut child) = sent {
        let _ = std::thread::Builder::new()
            .name("argus-notify".into())
            .spawn(move || child.wait());
    }
}

// ---- Windows shell only ----

pub fn window_title(_window: &gpui_kit::gpui::Window) -> String {
    argus_app::config::app_title()
}
pub fn shutdown(_app: &Host) {}
pub fn test_tray_delay() -> Option<Duration> {
    None
}
pub fn set_tray_reading(_snapshot: &argus_core::Snapshot) {}
pub fn set_tray_update(_app: &Host, _version: Option<&str>) {}
pub fn apply_tray(_settings: &Settings) {}
pub fn apply_thresholds(_thresholds: &Thresholds) {}
pub fn apply_taskbar_monitor(_app: &Host, _monitor: &TaskbarMonitor) {}
pub fn mark_right_press() {}
pub fn right_press() -> Option<Instant> {
    None
}
pub fn tray_hover(_app: &Host, _rest: bool) {}
pub fn sample_anchor() -> Anchor {
    Anchor {
        icon: [0, 0, 24, 24],
        work: [0, 0, 1920, 1080],
        monitor: [0, 0, 1920, 1080],
        scale: 1.0,
        overflow: None,
        aside: None,
    }
}
pub fn flyout_open() -> bool {
    false
}
pub fn set_flyout_open(_open: bool) {}
pub fn set_card_open(_open: bool) {}
pub fn set_desktop_monitor_shown(_shown: bool) {}
pub fn cursor() -> [i32; 2] {
    [0, 0]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TaskbarAdjust {
    Start,
    To(u16),
    By(i32),
    TestDrag(i32),
    End { keep: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reach {
    pub side: TaskbarPlace,
    pub vertical: bool,
    pub offset: u16,
    pub whole: Option<u16>,
    pub most: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TaskbarAdjusted {
    pub reach: Reach,
    pub cut: usize,
    pub moved: bool,
    pub held: bool,
    pub taskbar: isize,
}

pub struct TaskbarPreview {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
    pub values: Vec<(String, [i32; 4])>,
    pub seams: Vec<[i32; 4]>,
}

pub fn clear_preview_painter() {}
pub fn taskbar_default_family() -> &'static str {
    "Sans"
}
pub fn taskbar_light() -> bool {
    false
}
pub fn taskbar_color(_light: bool) -> u32 {
    0xFF1A_1A1A
}
pub fn taskbar_preview(
    _groups: &[TaskbarGroup],
    _look: TaskbarLook,
    _family: &str,
    _light: bool,
    _scale: f32,
) -> Option<TaskbarPreview> {
    None
}
pub fn taskbar_gaps(
    _groups: &[TaskbarGroup],
    _look: TaskbarLook,
    _family: &str,
    _scale: f32,
    _gap: Gap,
) -> Vec<[i32; 4]> {
    Vec::new()
}
pub fn taskbar_place(monitor: &TaskbarMonitor) -> TaskbarPlace {
    monitor.place.unwrap_or(TaskbarPlace::Tray)
}
pub(crate) fn taskbar_window_count() -> Option<u8> {
    Some(0)
}
pub fn set_taskbar_readings(_groups: Vec<TaskbarGroup>, _format: ValueFormat) {}
pub fn taskbar_cut() -> Vec<String> {
    Vec::new()
}
pub fn taskbar_reach() -> Option<Reach> {
    None
}
pub(crate) fn taskbar_adjusted() -> Option<TaskbarAdjusted> {
    None
}
pub(crate) fn taskbar_adjust(_action: TaskbarAdjust) {}
pub fn taskbar_monitor_anchor() -> Option<Anchor> {
    None
}
pub fn taskbar_monitor_rect() -> Option<[i32; 4]> {
    None
}
pub fn taskbar_monitor_on() -> Option<(String, bool)> {
    None
}
pub(crate) fn taskbar_hovered() -> Option<(TaskbarTarget, Anchor)> {
    None
}
pub(crate) fn rest_on_test_taskbar(_target: TaskbarTarget) -> Option<(TaskbarTarget, Anchor)> {
    None
}
pub(crate) fn taskbar_lit() -> Option<(TaskbarTarget, [i32; 4], Vec<[i32; 4]>)> {
    None
}
pub fn desk_monitor_rect() -> Option<[i32; 4]> {
    None
}
pub fn desk_hovered() -> Option<(String, Anchor)> {
    None
}
pub fn desk_spot(_reading: &str) -> Option<Anchor> {
    None
}
pub fn set_test_taskbar_edge(_edge: &str) -> bool {
    false
}
pub fn set_test_taskbar_length(_length: Option<i32>) {}
pub fn set_test_taskbar_work(_height: Option<i32>) {}
pub(crate) fn set_test_taskbar_hover(_target: Option<TaskbarTarget>) {}
pub fn test_taskbar_panel_anchor() -> Option<Anchor> {
    None
}

pub(crate) mod displays {
    use serde::{Deserialize, Serialize};

    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Display {
        pub key: String,
        pub name: String,
        pub primary: bool,
        pub rect: [i32; 4],
        #[serde(skip)]
        pub monitor: isize,
    }

    impl Display {
        pub fn width(&self) -> i32 {
            self.rect[2] - self.rect[0]
        }
        pub fn height(&self) -> i32 {
            self.rect[3] - self.rect[1]
        }
    }

    pub fn displays() -> Vec<Display> {
        Vec::new()
    }
    pub fn set_test(_displays: Option<Vec<Display>>) {}
}

pub(crate) mod flyout {
    use super::WindowHandle;

    pub fn install(_window: &gpui_kit::gpui::Window) -> WindowHandle {
        WindowHandle
    }
    pub fn set_alpha(_window: WindowHandle, _alpha: Option<u8>) {}
    pub fn set_passive(_passive: bool) {}
    pub fn rect(_window: WindowHandle) -> [i32; 4] {
        [0; 4]
    }
    pub fn place(_window: WindowHandle, _x: i32, _y: i32, _w: i32, _h: i32) {}
    pub fn move_to(_window: WindowHandle, _x: i32, _y: i32) {}
    pub fn dismiss_on_foreground(_pair: Option<(WindowHandle, isize)>) {}
    pub fn activate(_window: WindowHandle) {}
    pub fn hide(_window: WindowHandle) {}
    pub fn visible(_window: WindowHandle) -> bool {
        false
    }
}

pub(crate) mod desk {
    use super::WindowHandle;
    use crate::settings::DesktopMonitor;
    use std::time::Duration;

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct Spot {
        pub reading: String,
        pub rect: [i32; 4],
    }

    /// The window, and word of changed displays: none comes.
    pub fn install(
        _window: &gpui_kit::gpui::Window,
    ) -> (WindowHandle, smol::channel::Receiver<()>) {
        (WindowHandle, smol::channel::bounded(1).1)
    }
    pub fn set_framed(_window: WindowHandle, _on: bool) {}
    pub fn stretched(x: i32, y: i32, _width: i32, _height: i32) -> (i32, i32) {
        (x, y)
    }
    pub fn reposition(_window: WindowHandle, _saved: Option<[i32; 2]>) -> bool {
        false
    }
    pub fn client_size(width: f32, height: f32, scale: f32) -> (i32, i32) {
        (
            (width * scale).round() as i32,
            (height * scale).round() as i32,
        )
    }
    pub fn client(_window: WindowHandle) -> Option<(i32, i32)> {
        None
    }
    pub fn lost_size(
        _client: Option<(i32, i32)>,
        _wanted: (i32, i32),
        _since: Option<Duration>,
    ) -> bool {
        false
    }
    pub fn position(_window: WindowHandle) -> (i32, i32) {
        (0, 0)
    }
    pub fn origin(_position: Option<[i32; 2]>, _w: i32, _h: i32, _margin: i32) -> (i32, i32) {
        (0, 0)
    }
    pub fn resized(x: i32, y: i32, _before: i32, _w: i32, _h: i32) -> (i32, i32) {
        (x, y)
    }
    pub fn show(_window: WindowHandle, _look: &DesktopMonitor, _x: i32, _y: i32, _w: i32, _h: i32) {
    }
    pub fn work_width(_at: Option<(i32, i32)>) -> i32 {
        1920
    }
    pub fn set_spots(_spots: Vec<Spot>) {}
    pub fn visible(_window: WindowHandle) -> bool {
        false
    }
    pub fn on_screen(_window: WindowHandle) -> bool {
        false
    }
    pub fn spot_count() -> usize {
        0
    }
}

/// The shortcut is kept as written, for settings carried between computers,
/// and never registered.
pub(crate) mod hotkey {
    use crate::{
        hotkey::HotkeyError,
        native_runtime::Host,
        settings::{Settings, Unsaved},
    };

    pub struct HotkeyChange {
        pub unsaved: Unsaved,
        pub finish: HotkeyFinish,
    }

    pub struct HotkeyFinish;

    impl HotkeyFinish {
        pub fn run(
            self,
            _app: &Host,
            saved: std::io::Result<()>,
        ) -> (Result<(), HotkeyError>, Option<Unsaved>) {
            (saved.map_err(|_| HotkeyError::SaveFailed), None)
        }
    }

    fn change(app: &Host, edit: impl Fn(&mut Settings) + Send + 'static) -> HotkeyChange {
        HotkeyChange {
            unsaved: app.settings().change(edit),
            finish: HotkeyFinish,
        }
    }

    pub fn error(_app: &Host) -> Option<HotkeyError> {
        None
    }
    pub fn set(app: &Host, text: &str) -> Result<HotkeyChange, HotkeyError> {
        let parsed = crate::hotkey::parse(text).map_err(|issue| HotkeyError::Invalid {
            shortcut: text.to_owned(),
            issue,
        })?;
        let canonical = parsed.canonical();
        Ok(change(app, move |s| s.hotkey = canonical.clone()))
    }
    pub fn set_enabled(app: &Host, enabled: bool) -> Result<HotkeyChange, HotkeyError> {
        Ok(change(app, move |s| s.hotkey_enabled = enabled))
    }
    pub fn suspend(_app: &Host) {}
    pub fn resume(_app: &Host) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chosen_theme_does_not_ask_the_desktop() {
        assert!(dark(Theme::Dark));
        assert!(!dark(Theme::Light));
    }
}
