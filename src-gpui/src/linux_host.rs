//! Linux host adapters for Windows-specific desktop lifecycle modules.

pub(crate) mod window_state {
    use std::path::PathBuf;

    pub fn install(_hwnd: isize, _path: PathBuf) {}
    pub fn flush() {}
}

pub(crate) mod window_motion {
    use std::sync::atomic::{AtomicBool, Ordering};

    static ENABLED: AtomicBool = AtomicBool::new(true);

    pub fn enabled() -> bool {
        ENABLED.load(Ordering::Acquire)
    }

    pub fn set_enabled(_hwnd: Option<isize>, on: bool) {
        ENABLED.store(on, Ordering::Release);
    }
}

pub(crate) mod memory_pressure {
    pub fn available_memory() -> usize {
        let Ok(text) = std::fs::read_to_string("/proc/meminfo") else {
            return 4 * 1024 * 1024 * 1024;
        };
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("MemAvailable:") {
                if let Some(kib) = rest
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u64>().ok())
                {
                    return kib.saturating_mul(1024).min(usize::MAX as u64) as usize;
                }
            }
        }
        4 * 1024 * 1024 * 1024
    }

    pub fn reduced(headroom: usize, current: bool) -> bool {
        const ENTER: usize = 512 * 1024 * 1024;
        const EXIT: usize = 1024 * 1024 * 1024;
        if current {
            headroom < EXIT
        } else {
            headroom < ENTER
        }
    }

    pub fn decommit_unused_heaps() {}

    pub fn release_process_memory() {}
}

/// One Argus for each user session. The first holds a lock and listens beside
/// it; a later start asks it for its window and ends.
pub(crate) mod instance {
    use crate::native_runtime::Host;
    use std::{
        fs::{File, OpenOptions},
        io,
        os::{
            fd::AsRawFd,
            unix::{
                fs::{MetadataExt, OpenOptionsExt},
                net::{UnixListener, UnixStream},
            },
        },
        path::{Path, PathBuf},
        sync::Mutex,
    };

    static LISTENER: Mutex<Option<UnixListener>> = Mutex::new(None);

    pub struct Owner {
        _lock: File,
        socket: PathBuf,
    }

    impl Drop for Owner {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.socket);
        }
    }

    #[derive(Debug)]
    pub struct InstanceError(i32);

    #[derive(Clone, Copy, Debug)]
    pub struct Code(pub i32);

    impl InstanceError {
        fn from(error: &io::Error) -> Self {
            Self(error.raw_os_error().unwrap_or(1))
        }
        pub fn report(&self) {
            eprintln!(
                "Argus: cannot tell whether it already runs: {}",
                io::Error::from_raw_os_error(self.0)
            );
        }
        pub fn code(&self) -> Code {
            Code(self.0)
        }
    }

    /// The session's own folder; without one, a folder of the user's in the
    /// shared one, refused where it is someone else's.
    fn folder() -> io::Result<PathBuf> {
        if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty()) {
            return Ok(dir.into());
        }
        use std::os::unix::fs::DirBuilderExt;
        // SAFETY: only reads the process's own user id.
        let user = unsafe { libc::geteuid() };
        let dir = std::env::temp_dir().join(format!("argus-{user}"));
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        let found = std::fs::symlink_metadata(&dir)?;
        if !found.is_dir() || found.uid() != user || found.mode() & 0o077 != 0 {
            return Err(io::Error::from_raw_os_error(libc::EACCES));
        }
        Ok(dir)
    }

    pub fn acquire(id: &str, args: &[String]) -> Result<Option<Owner>, InstanceError> {
        let dir = folder().map_err(|e| InstanceError::from(&e))?;
        acquire_in(&dir, id, args).map_err(|e| InstanceError::from(&e))
    }

    fn acquire_in(dir: &Path, id: &str, args: &[String]) -> io::Result<Option<Owner>> {
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(dir.join(format!("{id}.lock")))?;
        let socket = dir.join(format!("{id}.sock"));
        // SAFETY: the file is open for the call.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EWOULDBLOCK) {
                return Err(error);
            }
            // A start at sign-in asks for no window.
            if !args.iter().any(|arg| arg == "--hidden") {
                let _ = UnixStream::connect(&socket);
            }
            return Ok(None);
        }
        // Left by a run that was ended: the lock says nobody listens there.
        let _ = std::fs::remove_file(&socket);
        *LISTENER.lock().unwrap() = UnixListener::bind(&socket).ok();
        Ok(Some(Owner {
            _lock: lock,
            socket,
        }))
    }

    /// Shows the window for later starts, from now on.
    pub fn answer(host: &Host) {
        let Some(listener) = LISTENER.lock().unwrap().take() else {
            return;
        };
        let host = host.clone();
        let _ = std::thread::Builder::new()
            .name("argus-instance".into())
            .spawn(move || {
                for asked in listener.incoming() {
                    if asked.is_err() {
                        break;
                    }
                    crate::shell::show_main(&host);
                }
            });
    }

    pub fn shutdown(_host: &Host) {}

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_second_start_reaches_the_first_and_the_place_is_free_after_it() {
            let dir = std::env::temp_dir().join(format!("argus-instance-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let owner = acquire_in(&dir, "one", &[]).unwrap().unwrap();
            let listener = LISTENER.lock().unwrap().take().unwrap();
            assert!(acquire_in(&dir, "one", &[]).unwrap().is_none());
            assert!(listener.accept().is_ok());
            drop(owner);
            assert!(acquire_in(&dir, "one", &[]).unwrap().is_some());
            LISTENER.lock().unwrap().take();
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
}

/// The records of Argus's own memory use read Windows counters.
pub(crate) mod memory_report {
    use argus_core::diagnostics::memory::Estimate;
    use std::time::Instant;

    pub(crate) struct HostStats {
        #[expect(dead_code, reason = "read by the Windows records")]
        pub metadata: Option<[Estimate; 2]>,
        #[expect(dead_code, reason = "read by the Windows records")]
        pub services: Option<Estimate>,
        #[expect(dead_code, reason = "read by the Windows records")]
        pub taskbar: Option<u8>,
    }

    pub(crate) fn start(_started: Instant, _host: impl Fn() -> HostStats + Send + 'static) {}
    pub(crate) fn publish_ui(_sizes: [(&'static str, Option<Estimate>); 10]) {}
    pub(crate) fn page<T>(_page: T) {}
    pub(crate) fn monitors(_desk: bool, _shown: bool, _taskbar: bool) {}
    pub(crate) fn finish() {}
}

pub(crate) mod ui_stall {
    pub(crate) fn install() {}
    pub(crate) fn checking<T>(check: impl FnOnce() -> T) -> T {
        check()
    }
}

/// Removing what a portable Windows copy leaves in the system. A Linux
/// package manager does that; the interface does not offer it here.
pub(crate) mod portable_cleanup {
    use crate::{help::Guided, native_runtime::Host};
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "camelCase", default)]
    pub struct PortableCleanupReport {
        pub delete_pending: bool,
        pub copy_locked: bool,
        pub data_left: Vec<String>,
    }

    pub fn data_deleted() -> bool {
        false
    }
    pub fn run_mode() -> Option<i32> {
        None
    }
    pub fn run(_app: &Host, _delete_data: bool) -> Result<PortableCleanupReport, Guided> {
        Err(Guided::from(argus_core::tr!(
            "common.sensorGap.unsupported"
        )))
    }
    pub fn reveal_and_quit(_app: &Host) -> Result<(), String> {
        Err(argus_core::tr!("common.sensorGap.unsupported"))
    }
    pub fn open_windows_apps_settings() -> Result<(), String> {
        Err(argus_core::tr!("common.sensorGap.unsupported"))
    }
    pub fn format_leftover_paths(paths: &[String]) -> String {
        paths.join("\n")
    }
}

/// Starting with the session: an entry in the user's autostart folder.
pub(crate) mod autostart {
    use crate::native_runtime::Host;
    use std::{
        fs, io,
        path::{Path, PathBuf},
    };

    const FILE: &str = "dev.argus.taskmanager.desktop";

    fn entry() -> Option<PathBuf> {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".config")))?;
        Some(config.join("autostart").join(FILE))
    }

    /// The file a start is made from: the AppImage rather than the program
    /// inside it, whose place is gone once it ends.
    fn program() -> Result<PathBuf, String> {
        match std::env::var_os("APPIMAGE").map(PathBuf::from) {
            Some(image) if image.is_absolute() && image.is_file() => Ok(image),
            _ => std::env::current_exe().map_err(|e| argus_core::os_message::io_error(&e)),
        }
    }

    /// `path` as one quoted argument of an `Exec` line, whose value is itself
    /// a string with escapes; none for a path no entry can hold.
    fn quoted(path: &Path) -> Option<String> {
        let mut text = String::from("\"");
        for c in path.to_str()?.chars() {
            match c {
                '"' | '`' | '$' => text.extend(["\\\\", &c.to_string()]),
                '\\' => text.push_str("\\\\\\\\"),
                '%' => text.push_str("%%"),
                c if c.is_control() => return None,
                c => text.push(c),
            }
        }
        text.push('"');
        Some(text)
    }

    fn on(text: &str) -> bool {
        let value = |key: &str| {
            text.lines()
                .filter_map(|line| line.split_once('='))
                .find(|(name, _)| name.trim() == key)
                .map(|(_, value)| value.trim().eq_ignore_ascii_case("true"))
        };
        value("Hidden") != Some(true) && value("X-GNOME-Autostart-enabled") != Some(false)
    }

    pub fn enabled(_name: &str) -> bool {
        entry()
            .and_then(|path| fs::read_to_string(path).ok())
            .is_some_and(|text| on(&text))
    }

    pub fn disable(_name: &str) -> Result<(), String> {
        match entry().map(fs::remove_file) {
            Some(Err(e)) if e.kind() != io::ErrorKind::NotFound => {
                Err(argus_core::os_message::io_error(&e))
            }
            _ => Ok(()),
        }
    }

    pub fn running_as_copy() -> bool {
        false
    }

    pub fn enable_current(name: &str) -> Result<(), String> {
        let failed = |e: io::Error| argus_core::os_message::io_error(&e);
        let missing = || failed(io::ErrorKind::NotFound.into());
        let path = entry().ok_or_else(missing)?;
        let program = quoted(&program()?).ok_or_else(missing)?;
        let folder = path.parent().ok_or_else(missing)?;
        fs::create_dir_all(folder).map_err(failed)?;
        fs::write(
            &path,
            format!(
                "[Desktop Entry]\nType=Application\nName={name}\nExec={program}\n\
                 Icon=dev.argus.taskmanager\nX-GNOME-Autostart-enabled=true\n"
            ),
        )
        .map_err(failed)
    }

    pub fn enable_installed(name: &str) -> Result<(), String> {
        enable_current(name)
    }
    pub fn enable_admin(_app: &Host, _path: &Path) -> Result<(), String> {
        enable_current("Argus")
    }
    pub fn installed(_name: &str) -> Option<PathBuf> {
        None
    }
    pub fn follow_admin(_app: &Host, _old_source: Option<&Path>) {}

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_path_stays_one_argument() {
            assert_eq!(quoted(Path::new("/opt/a b/x")).unwrap(), "\"/opt/a b/x\"");
            assert_eq!(quoted(Path::new("/a$b%c")).unwrap(), "\"/a\\\\$b%%c\"");
            assert_eq!(quoted(Path::new("/a\nb")), None);
        }

        #[test]
        fn an_entry_turned_off_by_the_desktop_counts_as_off() {
            assert!(on("[Desktop Entry]\nExec=argus\n"));
            assert!(!on("Hidden=true\n"));
            assert!(!on("X-GNOME-Autostart-enabled=false\n"));
        }
    }
}

pub(crate) mod packaging {
    pub fn run_mode() -> Option<i32> {
        None
    }

    pub fn is_installed() -> bool {
        false
    }
}

pub(crate) mod leftovers {
    pub fn is_close_arg(arg: &str) -> bool {
        arg == "--argus-close-copies"
    }

    pub fn close_copies(_id: &str) {}
}

pub(crate) mod automation {
    use crate::native_runtime::Host;
    use argus_app::automation::AccessStatus;

    pub fn run_mode(_id: &str) -> Option<i32> {
        None
    }

    pub fn apply(_host: &Host, _on: bool) {}

    pub fn status(_host: &Host) -> AccessStatus {
        AccessStatus::default()
    }

    pub fn shutdown() {}
}
