//! Save/open dialogs: the desktop's own, through its portal.
use gpui_kit::Window;
use std::path::PathBuf;

/// What a dialog asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pick {
    /// Where to save a file.
    Save,
    /// A file to open.
    File,
    /// A folder.
    Folder,
}

/// Shows `dialog` and waits for the answer.
pub(crate) fn show(
    dialog: rfd::FileDialog,
    _main: isize,
    _elevated: bool,
    pick: Pick,
) -> Option<PathBuf> {
    match pick {
        Pick::Save => dialog.save_file(),
        Pick::File => dialog.pick_file(),
        Pick::Folder => dialog.pick_folder(),
    }
}

/// Shows `dialog` for `window`, which it stays above; the receiver gets the
/// answer.
pub(crate) fn start(
    window: &Window,
    elevated: bool,
    dialog: rfd::FileDialog,
    pick: Pick,
) -> std::io::Result<smol::channel::Receiver<Option<PathBuf>>> {
    let dialog = dialog.set_parent(window);
    let (tx, rx) = smol::channel::bounded(1);
    std::thread::Builder::new()
        .name("argus-file-picker".into())
        .spawn(move || {
            let _ = tx.send_blocking(show(dialog, 0, elevated, pick));
        })?;
    Ok(rx)
}
