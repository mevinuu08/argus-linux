//! Top-level windows and their processes, as an X11 window manager lists them.
//! Under Wayland only programs running through XWayland are in that list; the
//! others are found by their systemd scope (`app_identity`).

use std::sync::Arc;

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt};
use x11rb::rust_connection::RustConnection;

use crate::app_windows::TaskbarWindow;

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _NET_CLIENT_LIST,
        _NET_WM_PID,
        _NET_WM_NAME,
        _NET_WM_WINDOW_TYPE,
        _NET_WM_WINDOW_TYPE_DESKTOP,
        _NET_WM_WINDOW_TYPE_DOCK,
        _NET_WM_STATE,
        _NET_WM_STATE_SKIP_TASKBAR,
        UTF8_STRING,
    }
}

/// How many samples to wait after a failed connection before the next try.
const RETRY_AFTER: u32 = 30;

struct Session {
    connection: RustConnection,
    root: u32,
    atoms: Atoms,
}

impl Session {
    fn open() -> Option<Self> {
        std::env::var_os("DISPLAY").filter(|name| !name.is_empty())?;
        let (connection, screen) = RustConnection::connect(None).ok()?;
        let root = connection.setup().roots.get(screen)?.root;
        let atoms = Atoms::new(&connection).ok()?.reply().ok()?;
        Some(Self {
            connection,
            root,
            atoms,
        })
    }

    fn numbers(&self, window: u32, name: Atom, kind: AtomEnum) -> Option<Vec<u32>> {
        let reply = self
            .connection
            .get_property(false, window, name, kind, 0, 4096)
            .ok()?
            .reply()
            .ok()?;
        Some(reply.value32()?.collect())
    }

    fn title(&self, window: u32) -> Arc<str> {
        let read = |name: Atom, kind: Atom| {
            let reply = self
                .connection
                .get_property(false, window, name, kind, 0, 256)
                .ok()?
                .reply()
                .ok()?;
            let text = String::from_utf8_lossy(&reply.value);
            let text = text.trim();
            (!text.is_empty()).then(|| Arc::from(text))
        };
        read(self.atoms._NET_WM_NAME, self.atoms.UTF8_STRING)
            .or_else(|| read(AtomEnum::WM_NAME.into(), AtomEnum::STRING.into()))
            .unwrap_or_default()
    }

    /// None once the connection no longer answers.
    fn windows(&self) -> Option<Vec<TaskbarWindow>> {
        let atoms = &self.atoms;
        // An empty list is a window manager without the hint, not a failure.
        self.connection.get_input_focus().ok()?.reply().ok()?;
        let clients = self
            .numbers(self.root, atoms._NET_CLIENT_LIST, AtomEnum::WINDOW)
            .unwrap_or_default();
        let has = |window, name, unwanted: &[Atom]| {
            self.numbers(window, name, AtomEnum::ATOM)
                .is_some_and(|values| values.iter().any(|value| unwanted.contains(value)))
        };
        Some(
            clients
                .into_iter()
                .filter(|&window| {
                    !has(
                        window,
                        atoms._NET_WM_WINDOW_TYPE,
                        &[
                            atoms._NET_WM_WINDOW_TYPE_DESKTOP,
                            atoms._NET_WM_WINDOW_TYPE_DOCK,
                        ],
                    ) && !has(
                        window,
                        atoms._NET_WM_STATE,
                        &[atoms._NET_WM_STATE_SKIP_TASKBAR],
                    )
                })
                .filter_map(|window| {
                    let pid = *self
                        .numbers(window, atoms._NET_WM_PID, AtomEnum::CARDINAL)?
                        .first()?;
                    (pid > 0).then(|| TaskbarWindow {
                        pid,
                        handle: window as isize,
                        title: self.title(window),
                        hung_since: None,
                    })
                })
                .collect(),
        )
    }
}

/// Keeps one connection open between samples.
#[derive(Default)]
pub(super) struct WindowList {
    session: Option<Session>,
    wait: u32,
}

impl WindowList {
    pub(super) fn read(&mut self) -> Vec<TaskbarWindow> {
        if self.session.is_none() {
            if self.wait > 0 {
                self.wait -= 1;
                return Vec::new();
            }
            self.session = Session::open();
            if self.session.is_none() {
                self.wait = RETRY_AFTER;
            }
        }
        let windows = self.session.as_ref().and_then(Session::windows);
        if windows.is_none() {
            self.session = None;
        }
        windows.unwrap_or_default()
    }
}
