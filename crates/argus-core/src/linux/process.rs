//! Linux process enumeration and per-process CPU, memory and disk rates from
//! `/proc`.
//!
//! Every sample reads two or three small files of each process. What rarely
//! changes (paths, command lines, accounts, open file counts) is read when a
//! process appears and then a few processes at a time.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use crate::app_windows::TaskbarWindow;
use crate::collector::ProcessSource;
use crate::identity::NtBirthTicks;
use crate::meta::{FileMeta, MetaStore};
use crate::process::{Facts, ProcessCounters, ProcessRow};
use crate::system::CycleUsage;

use super::app_identity::{build_meta_lookup_key, read_cgroup_info};
use super::x11_windows::WindowList;
use super::{birth_ms, clock_ticks_per_sec, page_size_bytes, read_boot_time_secs};

/// Slowly changing details of a process are read again after this many samples.
const REFRESH_EVERY: u64 = 16;
/// `PF_KTHREAD` in the flags field of `/proc/<pid>/stat`.
const KERNEL_THREAD: u64 = 0x0020_0000;
/// The kernel cuts process names to this many bytes.
const COMM_LIMIT: usize = 15;

#[derive(Debug, PartialEq, Eq)]
struct ProcStat<'a> {
    comm: &'a str,
    state: char,
    ppid: u32,
    flags: u64,
    minflt: u64,
    majflt: u64,
    utime: u64,
    stime: u64,
    priority: i32,
    threads: u32,
    starttime: u64,
    vsize: u64,
}

fn parse_proc_stat(text: &str) -> Option<ProcStat<'_>> {
    // The name can hold spaces and closing parentheses.
    let (_, after) = text.split_once('(')?;
    let (comm, rest) = after.rsplit_once(')')?;
    let mut fields = [""; 21];
    let mut count = 0;
    for (slot, field) in fields.iter_mut().zip(rest.split_ascii_whitespace()) {
        *slot = field;
        count += 1;
    }
    if count < fields.len() {
        return None;
    }
    let number = |at: usize| fields[at].parse::<u64>().ok();
    Some(ProcStat {
        comm,
        state: fields[0].chars().next()?,
        ppid: fields[1].parse().ok()?,
        flags: number(6)?,
        minflt: number(7)?,
        majflt: number(9)?,
        utime: number(11)?,
        stime: number(12)?,
        priority: fields[15].parse().ok()?,
        threads: fields[17].parse().ok()?,
        starttime: number(19)?,
        vsize: number(20)?,
    })
}

/// Pages from `/proc/<pid>/statm`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Pages {
    resident: u64,
    /// Resident pages backed by files or shared memory.
    shared: u64,
    data: u64,
}

impl Pages {
    fn parse(text: &str) -> Option<Self> {
        let mut fields = text.split_ascii_whitespace().map(|f| f.parse::<u64>().ok());
        let resident = fields.nth(1)??;
        let shared = fields.next()??;
        let data = fields.nth(2)??;
        Some(Self {
            resident,
            shared,
            data,
        })
    }

    /// Memory only this process has, as GNOME System Monitor's Memory column:
    /// it adds up over an app's processes without counting libraries twice.
    fn private(self) -> u64 {
        self.resident.saturating_sub(self.shared)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ProcIo {
    rchar: u64,
    wchar: u64,
    read_bytes: u64,
    write_bytes: u64,
}

impl ProcIo {
    fn parse(text: &str) -> Option<Self> {
        let mut io = Self::default();
        let mut found = 0;
        for line in text.lines() {
            let Some((key, value)) = line.split_once(": ") else {
                continue;
            };
            let slot = match key {
                "rchar" => &mut io.rchar,
                "wchar" => &mut io.wchar,
                "read_bytes" => &mut io.read_bytes,
                "write_bytes" => &mut io.write_bytes,
                _ => continue,
            };
            *slot = value.trim().parse().ok()?;
            found += 1;
        }
        (found == 4).then_some(io)
    }
}

/// Reads small `/proc` files into one buffer.
#[derive(Default)]
struct Reader {
    path: String,
    data: Vec<u8>,
}

impl Reader {
    fn read(&mut self, pid: u32, file: &str) -> std::io::Result<&str> {
        use std::fmt::Write;
        self.path.clear();
        let _ = write!(self.path, "/proc/{pid}/{file}");
        self.data.clear();
        fs::File::open(&self.path)?.read_to_end(&mut self.data)?;
        // A process may give itself a name that is not UTF-8.
        if std::str::from_utf8(&self.data).is_err() {
            self.data = String::from_utf8_lossy(&self.data)
                .into_owned()
                .into_bytes();
        }
        Ok(std::str::from_utf8(&self.data).unwrap_or_default())
    }
}

fn read_cmdline(dir: &Path) -> Option<Arc<str>> {
    let bytes = fs::read(dir.join("cmdline")).ok()?;
    let parts: Vec<_> = bytes
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(String::from_utf8_lossy)
        .collect();
    (!parts.is_empty()).then(|| Arc::from(parts.join(" ")))
}

fn read_exe_path(dir: &Path) -> Option<Arc<str>> {
    let path = fs::read_link(dir.join("exe")).ok()?;
    let path = path.to_string_lossy();
    // The program was replaced or removed, by an update say, while it runs.
    let path = path.strip_suffix(" (deleted)").unwrap_or(&path);
    (!path.is_empty()).then(|| Arc::from(path))
}

/// Open files. Linux 6.2 reports the number as the folder's size; before
/// that, the entries are counted.
fn count_handles(dir: &Path) -> u32 {
    let dir = dir.join("fd");
    match fs::metadata(&dir) {
        Ok(folder) if folder.len() > 0 => folder.len() as u32,
        Ok(_) => fs::read_dir(&dir).map_or(0, |entries| entries.count() as u32),
        Err(_) => 0,
    }
}

/// The full program name where the kernel cut it: from the executable or the
/// first argument, if either begins with what is left.
fn full_name(comm: &str, path: Option<&str>, command_line: Option<&str>) -> Arc<str> {
    let base = |path: &str| path.rsplit('/').next().map(str::to_owned);
    if comm.len() < COMM_LIMIT {
        return Arc::from(comm);
    }
    path.and_then(base)
        .into_iter()
        .chain(
            command_line
                .and_then(|line| line.split(' ').next())
                .and_then(base),
        )
        .find(|name| name.starts_with(comm))
        .map_or_else(|| Arc::from(comm), Arc::from)
}

fn host_arch_label() -> &'static str {
    match std::env::consts::ARCH {
        "x86" => "x86",
        "aarch64" => "arm64",
        "arm" => "arm",
        _ => "x64",
    }
}

/// What a process keeps between samples.
struct Known {
    starttime: u64,
    comm: Box<str>,
    name: Arc<str>,
    path: Option<Arc<str>>,
    command_line: Option<Arc<str>>,
    uid: Option<u32>,
    /// Owns windows by its systemd scope, whatever display server runs.
    in_app_scope: bool,
    /// Starts applications without being part of them (`Scope::launcher`).
    launcher: bool,
    system: bool,
    lookup_key: String,
    file_meta: Option<Arc<FileMeta>>,
    handles: u32,
    /// The kernel lets this user read its disk counters.
    io_readable: bool,
    first_seen: Instant,
    ticks: u64,
    /// The part of `ticks` spent in the kernel.
    kernel_ticks: u64,
    io: Option<ProcIo>,
    peak: u64,
    seen: u64,
}

pub struct LinuxProcessSource {
    ticks_per_second: u64,
    page_size: u64,
    boot_time_secs: u64,
    current_uid: u32,
    show_users: bool,
    /// The rows that carry `ProcessExtra`.
    extra: crate::ExtraCounters,
    users: HashMap<u32, Option<Arc<str>>>,
    meta: Arc<MetaStore>,
    last_started: Option<Instant>,
    known: HashMap<u32, Known>,
    windows: std::cell::RefCell<WindowList>,
    reader: Reader,
    round: u64,
}

impl LinuxProcessSource {
    pub fn new() -> Self {
        Self::with_meta(MetaStore::inactive())
    }

    pub fn with_meta(meta: Arc<MetaStore>) -> Self {
        Self {
            ticks_per_second: clock_ticks_per_sec(),
            page_size: page_size_bytes(),
            boot_time_secs: read_boot_time_secs().unwrap_or(0),
            // SAFETY: `geteuid` has no preconditions and cannot fail.
            current_uid: unsafe { libc::geteuid() },
            show_users: false,
            extra: crate::ExtraCounters::Off,
            users: HashMap::new(),
            meta,
            last_started: None,
            known: HashMap::new(),
            windows: Default::default(),
            reader: Reader::default(),
            round: 0,
        }
    }

    pub(super) fn set_user_names(&mut self, enabled: bool) {
        self.show_users = enabled;
        if !enabled {
            self.users.clear();
        }
    }

    fn millis(&self, ticks: u64) -> u64 {
        (ticks as u128 * 1000 / self.ticks_per_second as u128) as u64
    }

    fn describe(&self, pid: u32, stat: &ProcStat<'_>, now: Instant) -> Known {
        let dir = Path::new("/proc").join(pid.to_string());
        let kernel = stat.flags & KERNEL_THREAD != 0;
        let (path, command_line) = if kernel {
            (None, None)
        } else {
            (read_exe_path(&dir), read_cmdline(&dir))
        };
        let name = full_name(stat.comm, path.as_deref(), command_line.as_deref());
        let scope = if kernel {
            Default::default()
        } else {
            read_cgroup_info(&dir, stat.comm)
        };
        let lookup_key = if kernel {
            String::new()
        } else {
            build_meta_lookup_key(
                path.as_deref().unwrap_or(&name),
                command_line.as_deref(),
                scope.app.as_deref(),
            )
        };
        Known {
            starttime: stat.starttime,
            comm: stat.comm.into(),
            name,
            path,
            command_line,
            uid: fs::metadata(&dir).ok().map(|dir| dir.uid()),
            in_app_scope: scope.desktop_app,
            launcher: scope.launcher,
            system: kernel || pid == 1 || scope.system,
            lookup_key,
            file_meta: None,
            handles: count_handles(&dir),
            io_readable: !kernel,
            first_seen: now,
            ticks: 0,
            kernel_ticks: 0,
            io: None,
            peak: 0,
            seen: 0,
        }
    }
}

impl Default for LinuxProcessSource {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessSource for LinuxProcessSource {
    fn sample_started(&self) -> Option<Instant> {
        self.last_started
    }

    fn set_extra_counters(&mut self, rows: crate::ExtraCounters) {
        self.extra = rows;
    }

    fn sample(
        &mut self,
        logical_cpus: u32,
        _precise_idle_fraction: Option<f64>,
    ) -> Vec<ProcessRow> {
        let now = Instant::now();
        let elapsed = self
            .last_started
            .replace(now)
            .map(|before| now.duration_since(before).as_secs_f64())
            .filter(|&seconds| seconds > 0.001);
        let capacity = self.ticks_per_second as f64 * f64::from(logical_cpus.max(1));
        self.round += 1;
        let round = self.round;

        let mut rows = Vec::with_capacity(self.known.len() + 16);
        let Ok(entries) = fs::read_dir("/proc") else {
            return rows;
        };
        let mut reader = std::mem::take(&mut self.reader);
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
            else {
                continue;
            };
            let Ok(text) = reader.read(pid, "stat") else {
                continue;
            };
            // The buffer is used again below, for this process's other files.
            let text = text.to_owned();
            let Some(stat) = parse_proc_stat(&text) else {
                continue;
            };

            let ticks = stat.utime.saturating_add(stat.stime);
            // A process keeps its PID and start time when it runs another
            // program, which its name nearly always shows.
            let previous = self
                .known
                .remove(&pid)
                .filter(|known| known.starttime == stat.starttime);
            let continued = previous.is_some();
            let mut known = match previous {
                Some(known) if *known.comm == *stat.comm => known,
                Some(old) => Known {
                    first_seen: old.first_seen,
                    ticks: old.ticks,
                    kernel_ticks: old.kernel_ticks,
                    io: old.io,
                    peak: old.peak,
                    ..self.describe(pid, &stat, now)
                },
                None => self.describe(pid, &stat, now),
            };
            if continued && (u64::from(pid) + round).is_multiple_of(REFRESH_EVERY) {
                let dir = entry.path();
                known.handles = count_handles(&dir);
                known.uid = fs::metadata(&dir).ok().map(|dir| dir.uid());
            }

            let kernel = stat.flags & KERNEL_THREAD != 0;
            let pages = if kernel {
                Pages::default()
            } else {
                reader
                    .read(pid, "statm")
                    .ok()
                    .and_then(Pages::parse)
                    .unwrap_or_default()
            };
            let io = if known.io_readable {
                match reader.read(pid, "io") {
                    Ok(text) => ProcIo::parse(text),
                    Err(error) => {
                        if error.kind() == std::io::ErrorKind::PermissionDenied {
                            known.io_readable = false;
                        }
                        None
                    }
                }
            } else {
                None
            };

            let cpu = match elapsed {
                Some(seconds) if continued => {
                    let used = ticks.saturating_sub(known.ticks) as f64;
                    (used / (seconds * capacity) * 100.0).clamp(0.0, 100.0) as f32
                }
                _ => 0.0,
            };
            let rate = |now: u64, before: u64| {
                elapsed.map(|seconds| (now.saturating_sub(before) as f64 / seconds).round() as u64)
            };
            let rates = known.io.zip(io).filter(|_| continued);
            let disk = |value: fn(&ProcIo) -> u64| {
                rates.and_then(|(before, now)| rate(value(&now), value(&before)))
            };
            let (disk_read, disk_write) = (disk(|io| io.read_bytes), disk(|io| io.write_bytes));
            let (io_read, io_write) = (disk(|io| io.rchar), disk(|io| io.wchar));

            let working_set = pages.resident.saturating_mul(self.page_size);
            known.peak = known.peak.max(working_set);
            let extra = self.extra.covers(pid).then(|| {
                // The kernel's part of the interval, or of the whole life.
                let (used, in_kernel) = match ticks.saturating_sub(known.ticks) {
                    0 => (ticks, stat.stime),
                    used => (used, stat.stime.saturating_sub(known.kernel_ticks)),
                };
                let share = (in_kernel as f32 / used.max(1) as f32).clamp(0.0, 1.0);
                Box::new(crate::ProcessExtra {
                    cpu_kernel: cpu * share,
                    cpu_user: cpu - cpu * share,
                    shared_ws: pages.shared.saturating_mul(self.page_size),
                    hard_faults: stat.majflt.min(u64::from(u32::MAX)) as u32,
                    ..Default::default()
                })
            });
            known.ticks = ticks;
            known.kernel_ticks = stat.stime;
            known.io = io;
            known.seen = round;
            if known.file_meta.is_none() && !known.lookup_key.is_empty() {
                known.file_meta = self.meta.get_or_request(&known.lookup_key);
            }
            let user_name = known.uid.filter(|_| self.show_users).and_then(|uid| {
                self.users
                    .entry(uid)
                    .or_insert_with(|| super::account_name(uid).map(Arc::from))
                    .clone()
            });
            let file_meta = known.file_meta.as_deref();
            rows.push(ProcessRow {
                pid,
                ppid: stat.ppid,
                create_time: birth_ms(self.boot_time_secs, stat.starttime),
                name: known.name.clone(),
                user_name,
                path: known.path.clone(),
                description: file_meta.and_then(|m| m.description.clone()),
                company: file_meta.and_then(|m| m.company.clone()),
                version: file_meta.and_then(|m| m.version.clone()),
                facts: Facts {
                    command_line: known.command_line.clone(),
                    architecture: (!kernel).then(host_arch_label),
                    elevated: known.uid.map(|uid| uid == 0),
                },
                icon: file_meta.and_then(|m| m.icon),
                cpu,
                cpu_time: self.millis(ticks),
                counters: ProcessCounters {
                    cpu_user_time: self.millis(stat.utime),
                    cpu_kernel_time: self.millis(stat.stime),
                    peak_working_set: known.peak,
                    virtual_size: stat.vsize,
                    page_faults: stat
                        .minflt
                        .saturating_add(stat.majflt)
                        .min(u64::from(u32::MAX)) as u32,
                    io_read_total: io.map_or(0, |io| io.read_bytes),
                    io_write_total: io.map_or(0, |io| io.write_bytes),
                    io_other_total: 0,
                },
                private_ws: pages.private().saturating_mul(self.page_size),
                working_set,
                commit: pages.data.saturating_mul(self.page_size),
                io_read: io_read.unwrap_or(0),
                io_write: io_write.unwrap_or(0),
                disk_read,
                disk_write,
                threads: stat.threads,
                handles: known.handles,
                session_id: u32::from(known.uid == Some(self.current_uid)),
                base_priority: stat.priority,
                suspended: matches!(stat.state, 'T' | 't'),
                windows_process: known.system,
                windows_core: kernel || pid == 1,
                // The kernel's threads fold into one row, under `kthreadd`.
                // What starts the user's applications keeps its own row, or
                // they would all be one, and end together.
                non_aggregatable: if kernel {
                    Some(false)
                } else {
                    known.launcher.then_some(true)
                },
                extra,
                ..ProcessRow::default()
            });
            self.known.insert(pid, known);
        }
        if self.extra != crate::ExtraCounters::Off {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| since.as_millis() as i64);
            let uptime = now.saturating_sub(self.boot_time_secs as i64 * 1000).max(0);
            crate::process::count_lineage(&mut rows, now, uptime as u64);
        }
        self.reader = reader;
        self.known.retain(|_, known| known.seen == round);
        self.meta.sweep();
        rows
    }

    fn cycle_usage(&self) -> Option<&CycleUsage> {
        None
    }

    fn taskbar_windows(&self) -> Vec<TaskbarWindow> {
        let mut windows = self.windows.borrow_mut().read();
        let titled: std::collections::HashSet<_> = windows.iter().map(|w| w.pid).collect();
        windows.extend(
            self.known
                .iter()
                .filter(|(pid, known)| known.in_app_scope && !titled.contains(pid))
                .map(|(&pid, _)| TaskbarWindow {
                    pid,
                    handle: 0,
                    title: Arc::from(""),
                    hung_since: None,
                }),
        );
        windows
    }

    /// Lets the graphics counters, which name processes by PID alone, tell
    /// whether the PID still belongs to the same process.
    fn instance(&self, pid: u32) -> Option<(NtBirthTicks, bool, Instant)> {
        let known = self.known.get(&pid)?;
        let birth = birth_ms(self.boot_time_secs, known.starttime);
        Some((NtBirthTicks::from_birth_ms(birth), false, known.first_seen))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINE: &str = "4210 (Web (Content) Helper) S 100 4210 100 0 -1 4194304 1234 0 5 0 150 45 0 0 20 0 12 0 98765 536870912 4096 18446744073709551615 0 0 0 0 0";

    #[test]
    fn parses_names_with_spaces_and_parentheses() {
        let stat = parse_proc_stat(LINE).unwrap();
        assert_eq!(stat.comm, "Web (Content) Helper");
        assert_eq!((stat.state, stat.ppid, stat.threads), ('S', 100, 12));
        assert_eq!((stat.minflt, stat.majflt), (1234, 5));
        assert_eq!((stat.utime, stat.stime, stat.priority), (150, 45, 20));
        assert_eq!((stat.starttime, stat.vsize), (98765, 536_870_912));
        assert_eq!(stat.flags & KERNEL_THREAD, 0);
    }

    #[test]
    fn refuses_a_line_that_ends_early() {
        assert_eq!(parse_proc_stat("12 (sh) S 1 12 12"), None);
        assert_eq!(parse_proc_stat(""), None);
    }

    #[test]
    fn asked_for_rows_tell_their_age_and_children() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let own = std::process::id();
        let mut source = LinuxProcessSource::new();
        source.set_extra_counters(crate::ExtraCounters::processes(vec![own]));
        let rows = source.sample(1, None);
        let extra = |pid: u32| {
            rows.iter()
                .find(|row| row.pid == pid)
                .unwrap()
                .extra
                .clone()
        };
        let mine = extra(own).unwrap();
        assert!(mine.children >= 1);
        assert!(mine.runtime.is_some_and(|age| age < 86_400_000));
        assert!(mine.shared_ws > 0);
        assert!(extra(child.id()).is_none());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn private_memory_leaves_shared_pages_out() {
        let pages = Pages::parse("5000 1200 800 10 0 900 0").unwrap();
        assert_eq!(
            pages,
            Pages {
                resident: 1200,
                shared: 800,
                data: 900
            }
        );
        assert_eq!(pages.private(), 400);
    }

    #[test]
    fn disk_counters_need_every_field() {
        let text = "rchar: 10\nwchar: 20\nsyscr: 1\nsyscw: 2\nread_bytes: 4096\nwrite_bytes: 8192\ncancelled_write_bytes: 0\n";
        assert_eq!(
            ProcIo::parse(text),
            Some(ProcIo {
                rchar: 10,
                wchar: 20,
                read_bytes: 4096,
                write_bytes: 8192
            })
        );
        assert_eq!(ProcIo::parse("rchar: 10\n"), None);
    }

    #[test]
    fn a_cut_name_is_completed_only_by_a_matching_program() {
        let name = |comm, path, line| full_name(comm, path, line).to_string();
        assert_eq!(
            name(
                "gnome-terminal-",
                Some("/usr/libexec/gnome-terminal-server"),
                None
            ),
            "gnome-terminal-server"
        );
        // A script keeps its own name rather than its interpreter's.
        assert_eq!(
            name(
                "networkd-dispat",
                Some("/usr/bin/python3.12"),
                Some("/usr/bin/python3 x")
            ),
            "networkd-dispat"
        );
        assert_eq!(name("bash", Some("/usr/bin/bash"), None), "bash");
    }
}
