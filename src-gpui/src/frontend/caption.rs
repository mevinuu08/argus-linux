//! The title row's end: the window's caption buttons at the size Windows
//! gives its own, 46 × 32 px and flush with the window's top-right corner,
//! and before them the button that keeps the window above other windows.
//!
//! Minimize, maximize and close are native caption areas
//! (`WindowControlArea`): Windows hit-tests them as its own buttons, so the
//! maximize button keeps its snap layouts flyout, and their clicks go
//! through the platform window rather than through GPUI. Keeping on top is
//! an ordinary control of the client area.
use super::*;
use gpui_kit::component::{ActiveTheme, GlobalState, Icon, IconName, Sizable};

/// A caption button, as Windows draws its own.
const BUTTON_WIDTH: f32 = 46.;
const BUTTON_HEIGHT: f32 = 32.;

/// Whether Argus draws the caption buttons itself: always on Windows; on
/// Linux where the desktop leaves the title bar to the program (GNOME on
/// Wayland), or its own would come twice.
fn draws_caption(window: &Window) -> bool {
    cfg!(windows) || matches!(window.window_decorations(), Decorations::Client { .. })
}

/// The preference that keeps the main window above other windows.
pub(super) const KEEP_ON_TOP: &str = "alwaysOnTop";
/// The keep-on-top button, and its test anchor.
pub(super) const KEEP_ON_TOP_BUTTON: &str = "caption-on-top";

impl Desktop {
    /// Whether the main window stays above other windows.
    pub(super) fn keeps_on_top(&self) -> bool {
        self.prefs.get(KEEP_ON_TOP, false)
    }

    /// Keeps the main window above other windows, or returns it to the
    /// normal level. Test instances keep their place at the bottom of the
    /// desktop: above every window, one would cover the desktop in use.
    pub(super) fn keep_on_top(&mut self, on: bool) {
        self.prefs.set(KEEP_ON_TOP, on);
        if !self.options.test {
            crate::platform::keep_on_top(&self.host, on);
        }
    }

    /// The title row: `content` drags the window, and so does the room
    /// under the caption buttons.
    pub(super) fn title_row(
        &self,
        content: impl IntoElement,
        height: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let show_caption = draws_caption(window);
        drags_window(div().id("title-bar"))
            .h(height)
            .flex_shrink_0()
            .flex()
            .flex_row()
            .child(
                div()
                    .h_full()
                    .w_0()
                    .flex_grow(1.)
                    .min_w_0()
                    .window_control_area(WindowControlArea::Drag)
                    .child(content),
            )
            .when(show_caption, |row| {
                row.child(
                    div()
                        .h_full()
                        .flex_shrink_0()
                        .flex()
                        .flex_col()
                        // Keep the glyphs above the same dim that covers the page
                        // and the transparent space between the caption buttons.
                        .child(deferred(self.caption_buttons(window, cx)))
                        .child(
                            div()
                                .w_full()
                                .flex_grow(1.)
                                .window_control_area(WindowControlArea::Drag),
                        ),
                )
            })
    }

    /// Keep on top, minimize, maximize (restore while maximized) and close.
    fn caption_buttons(&self, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let ink = cx.theme().foreground;
        let on_top = self.keeps_on_top();
        let control: SharedString = KEEP_ON_TOP_BUTTON.into();
        let title = label(if on_top {
            "shell.window.onTopOff"
        } else {
            "shell.window.onTop"
        });
        let p = self.nav.palette;
        let keep = caption_button(KEEP_ON_TOP_BUTTON, plain(cx), cx)
            .role(Role::Button)
            .aria_label(label("shell.window.onTop"))
            .aria_toggled(if on_top {
                Toggled::True
            } else {
                Toggled::False
            })
            .tooltip(move |window, cx| widgets::tooltip(title.clone(), window, cx))
            // Kept on top, the pin is filled with the accent.
            .child(self.moving_icon(
                &control,
                if on_top { "PinFilledIcon" } else { "PinIcon" },
                Some(if on_top { p.accent } else { ink }),
                Some(px(14.)),
            ))
            .child(self.icon_probe(&control))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, window, cx| {
                this.act(
                    FrontendAction::Preference(KEEP_ON_TOP.into(), json!(!on_top)),
                    window,
                    cx,
                )
            }));
        div()
            .flex()
            .h(px(BUTTON_HEIGHT))
            // A window cannot put itself above others on Wayland.
            .when(cfg!(windows), |buttons| buttons.child(keep))
            .children(window_buttons(window, cx))
    }
}

/// A caption's fill under the pointer and pressed, and its glyph then.
type Colors = (Hsla, Hsla, Hsla);

fn plain(cx: &App) -> Colors {
    let theme = cx.theme();
    (
        theme.secondary_hover,
        theme.secondary_active,
        theme.secondary_foreground,
    )
}

fn caption_button(id: &'static str, (hover, press, hover_ink): Colors, cx: &App) -> Stateful<Div> {
    div()
        .id(id)
        .relative()
        .flex_shrink_0()
        .w(px(BUTTON_WIDTH))
        .h(px(BUTTON_HEIGHT))
        .flex()
        .items_center()
        .justify_center()
        .text_color(cx.theme().foreground)
        .hover(move |s| s.bg(hover).text_color(hover_ink))
        .active(move |s| s.bg(press).text_color(hover_ink))
}

/// Minimize, maximize (restore while maximized) and close, for every window
/// that draws its own title. Their colours are the component library's
/// caption roles: the secondary fill, and Windows red under a white glyph
/// for close.
pub(super) fn window_buttons(window: &Window, cx: &App) -> [Stateful<Div>; 3] {
    let native = |id, area, glyph: IconName, colors| {
        caption_button(id, colors, cx)
            .window_control_area(area)
            .child(Icon::new(glyph).small())
    };
    let theme = cx.theme();
    let close = (theme.danger, theme.danger_active, theme.danger_foreground);
    let (size, glyph) = if window.is_maximized() {
        ("restore", IconName::WindowRestore)
    } else {
        ("maximize", IconName::WindowMaximize)
    };
    let buttons = [
        native(
            "minimize",
            WindowControlArea::Min,
            IconName::WindowMinimize,
            plain(cx),
        ),
        native(size, WindowControlArea::Max, glyph, plain(cx)),
        native(
            "close",
            WindowControlArea::Close,
            IconName::WindowClose,
            close,
        ),
    ];
    #[cfg(not(windows))]
    let buttons = answer_clicks(buttons);
    buttons
}

/// Windows works its caption areas itself; elsewhere the buttons do.
#[cfg(not(windows))]
fn answer_clicks([minimize, size, close]: [Stateful<Div>; 3]) -> [Stateful<Div>; 3] {
    // The press is the button's: it does not move the window as well.
    let own = |button: Stateful<Div>| {
        button.on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
    };
    [
        own(minimize).on_click(|_, window, _| window.minimize_window()),
        own(size).on_click(|_, window, _| window.zoom_window()),
        own(close).on_click(|_, window, _| window.remove_window()),
    ]
}

/// A press on `row` moves the window; it never starts a text selection. A
/// press on the caption arrives through the hit test, and the move loop
/// swallows its release, so a selection started by it would follow the
/// pointer afterwards.
pub(super) fn drags_window(row: Stateful<Div>) -> Stateful<Div> {
    let row = row.on_mouse_down(MouseButton::Left, |_, _window, cx| {
        GlobalState::suppress_text_selection(cx);
        #[cfg(not(windows))]
        if draws_caption(_window) {
            _window.start_window_move();
        }
    });
    // As a title bar does; Windows does it for its caption areas.
    #[cfg(not(windows))]
    let row = row.on_click(|event, window, _| {
        if event.click_count() == 2 && draws_caption(window) {
            window.zoom_window();
        }
    });
    row
}
