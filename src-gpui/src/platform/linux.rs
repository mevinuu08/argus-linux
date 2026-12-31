//! Linux platform adapter for the GPUI host.

use crate::{Options, native_runtime::Host};
use gpui_kit::{App, Window};

#[path = "file_picker_linux.rs"]
pub(crate) mod file_picker;

pub(crate) fn attach_window(host: &Host, _options: &Options, window: &mut Window, _cx: &mut App) {
    host.bind_window();
    crate::instance::answer(host);
    host.app()
        .sampler
        .send(crate::sampler::Control::SetWindowProbe(Box::new(|| {
            crate::shell::sampling_state(0)
        })));
    let owner = host.clone();
    window
        .observe_window_visibility(move |visibility, _, _| {
            crate::shell::sight_changed(&owner, visibility.is_visible());
        })
        .detach();
    let host = host.clone();
    window
        .observe_window_appearance(move |window, _| {
            use gpui_kit::gpui::WindowAppearance::{Dark, VibrantDark};
            let dark = matches!(window.appearance(), Dark | VibrantDark);
            crate::shell::system_theme_changed(&host, dark);
        })
        .detach();
}

/// A window cannot put itself above others on Wayland; not offered.
pub(crate) fn keep_on_top(_host: &Host, _on: bool) {}

pub(crate) fn promote_probe(_host: &Host, _test: bool) {}

/// The desktop's theme colours the frame.
pub(crate) fn dark_frame(_window: &Window, _dark: bool) {}

pub(crate) fn show_beneath(window: &Window, _bounds: gpui_kit::Bounds<gpui_kit::Pixels>) {
    window.activate_window();
}

/// Accessibility comes with the window here (AT-SPI, through AccessKit).
pub(crate) fn register_view_providers() {}

pub(crate) fn logon_session() -> Option<u32> {
    None
}

pub(crate) fn opaque_window() -> bool {
    false
}

pub(crate) fn raw_window(handle: isize) -> isize {
    handle
}

/// Pixels on each side of the first press, as GTK has it.
pub(crate) fn double_click_distance() -> (i32, i32) {
    (5, 5)
}

pub(crate) fn supports_backdrop() -> bool {
    false
}

pub(crate) fn is_dark(theme: crate::settings::Theme) -> bool {
    crate::shell::dark(theme)
}

pub(crate) fn system_motion() -> bool {
    crate::shell::animations_enabled()
}

pub(crate) fn process_window(_pid: u32) -> Option<argus_core::app_windows::ProcessWindow> {
    None
}

pub(crate) fn window_state(_handle: isize) -> Option<argus_core::app_windows::WindowState> {
    None
}

pub(crate) fn start_window_picker(_host: &Host) {}

pub(crate) fn cancel_window_picker(_host: &Host) {}

pub(crate) fn double_click_time() -> std::time::Duration {
    std::time::Duration::from_millis(400)
}

/// How the curves move unless the user chose otherwise (`motion.chartMode`).
/// Every frame draws the whole window here, where Windows moves the curves'
/// textures alone: a pixel at a time takes a fraction of the frames.
pub(crate) const CHART_MODE: &str = "pixel";

pub(crate) const KERNEL_SENSORS_SUPPORTED: bool = false;

pub(crate) const INSTALLER_ARCH: &str = if cfg!(target_arch = "aarch64") {
    "arm64"
} else {
    "x64"
};

pub(crate) fn update_targets() -> [String; 2] {
    let platform = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
    [platform.clone(), format!("{platform}-appimage")]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NonInteractiveSession {
    pub reason: String,
}

impl NonInteractiveSession {
    pub(crate) fn session_label(&self) -> String {
        self.reason.clone()
    }

    pub(crate) fn station_flags_label(&self) -> String {
        "none".into()
    }
}

impl std::fmt::Display for NonInteractiveSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cannot start Argus without a graphical display ({})",
            self.reason
        )
    }
}

pub(crate) fn require_interactive_desktop() -> Result<(), NonInteractiveSession> {
    let has_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty());
    let has_x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
    if has_wayland || has_x11 {
        Ok(())
    } else {
        Err(NonInteractiveSession {
            reason: "neither WAYLAND_DISPLAY nor DISPLAY is set".into(),
        })
    }
}
