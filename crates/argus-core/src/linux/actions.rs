//! Linux process control operations via POSIX signals and `setpriority`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::actions::{ActionError, Priority, TreeKillReport};
use crate::identity::{BirthTime, ProcessBirthMs};

use super::app_identity::process_holds_session;
use super::{birth_ms, read_boot_time_secs};

fn map_errno(err: io::Error) -> ActionError {
    match err.raw_os_error() {
        Some(libc::ESRCH) => ActionError::NotFound,
        Some(libc::EPERM) | Some(libc::EACCES) => ActionError::AccessDenied,
        _ => ActionError::Failed,
    }
}

/// Reads `(ppid, start_ticks, nice)` from `/proc/<pid>/stat`.
pub(crate) fn read_proc_stat_fields(pid: u32) -> Option<(u32, u64, i32)> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rparen = text.rfind(')')?;
    let rest = text.get(rparen + 2..)?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // After `comm`: 0=state, 1=ppid, ..., 16=nice, ..., 19=starttime
    if fields.len() < 20 {
        return None;
    }
    let ppid = fields[1].parse::<u32>().ok()?;
    let nice = fields[16].parse::<i32>().ok()?;
    let start_ticks = fields[19].parse::<u64>().ok()?;
    Some((ppid, start_ticks, nice))
}

/// Whether `pid` is still the process the caller saw. A process that started
/// later under the same number must never be acted on in its place.
pub(crate) fn verify_pid_instance(
    pid: u32,
    create_time: ProcessBirthMs,
) -> Result<(), ActionError> {
    let (_, start_ticks, _) = read_proc_stat_fields(pid).ok_or(ActionError::NotFound)?;
    let boot = read_boot_time_secs().unwrap_or(0);
    let actual = birth_ms(boot, start_ticks);
    match (create_time.birth(), actual.birth()) {
        // The kernel derives the boot time from the clock, so setting the
        // clock moves every start time by the same whole seconds. It is
        // rounded, and may differ by one second between two reads.
        (BirthTime::Verified(expected), BirthTime::Verified(actual)) => {
            if (actual.get() - expected.get()).abs() <= 1_000 {
                Ok(())
            } else {
                Err(ActionError::NotFound)
            }
        }
        _ => Ok(()),
    }
}

/// A descriptor of the process the caller saw, never of a later one with the
/// same number.
pub(crate) fn hold(pid: u32, create_time: ProcessBirthMs) -> Result<OwnedFd, ActionError> {
    // SAFETY: `pidfd_open` takes plain integers.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0u32) };
    if fd < 0 {
        return Err(map_errno(io::Error::last_os_error()));
    }
    // SAFETY: the call returned a new descriptor that nothing else owns.
    let fd = unsafe { OwnedFd::from_raw_fd(fd as RawFd) };
    // Checked after the descriptor was opened: from here on the number and
    // the descriptor are the same process.
    verify_pid_instance(pid, create_time)?;
    Ok(fd)
}

/// Whether the process of a descriptor has ended, even if its parent has not
/// collected it yet. It takes no right over the process.
pub(crate) fn has_ended(process: &OwnedFd) -> Option<bool> {
    let mut poll = libc::pollfd {
        fd: process.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid entry, and no waiting.
    match unsafe { libc::poll(&mut poll, 1, 0) } {
        0 => Some(false),
        1 if poll.revents & libc::POLLIN != 0 => Some(true),
        _ => None,
    }
}

/// A process held by descriptor: signals sent through it reach that process or
/// none, even if its number is given to another one meanwhile.
struct Held {
    pid: u32,
    fd: OwnedFd,
}

impl Held {
    fn open(pid: u32, create_time: ProcessBirthMs) -> Result<Self, ActionError> {
        if pid <= 1 || pid == std::process::id() {
            return Err(ActionError::Refused);
        }
        let fd = hold(pid, create_time)?;
        // Ending or pausing it would take every open window along.
        if process_holds_session(pid) {
            return Err(ActionError::Critical);
        }
        Ok(Self { pid, fd })
    }

    fn signal(&self, signal: libc::c_int) -> Result<(), ActionError> {
        // SAFETY: a valid descriptor, a signal number and no extra data.
        let status = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.fd.as_raw_fd(),
                signal,
                std::ptr::null::<libc::siginfo_t>(),
                0u32,
            )
        };
        if status == 0 {
            Ok(())
        } else {
            Err(map_errno(io::Error::last_os_error()))
        }
    }

    /// Still running, not even waiting to be collected by its parent.
    fn alive(&self) -> bool {
        self.signal(0).is_ok()
    }
}

fn can_ask_for_password() -> bool {
    let has_gui =
        std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some();
    has_gui && Path::new(PKEXEC).is_file()
}

const PKEXEC: &str = "/usr/bin/pkexec";

/// Runs one system tool with administrator rights, after the system's own
/// password prompt. Argus itself never gets those rights.
fn run_pkexec(program: &str, args: &[String]) -> Result<(), ActionError> {
    if !can_ask_for_password() {
        return Err(ActionError::AccessDenied);
    }
    let output = std::process::Command::new(PKEXEC)
        .arg(program)
        .args(args)
        .output()
        .map_err(|_| ActionError::AccessDenied)?;
    if output.status.success() {
        return Ok(());
    }
    // 126: the prompt was closed. 127: not allowed, or no prompt could open.
    if matches!(output.status.code(), Some(126 | 127)) {
        return Err(ActionError::AccessDenied);
    }
    Err(ActionError::Failed)
}

fn tool(name: &str) -> String {
    let usr = format!("/usr/bin/{name}");
    if Path::new(&usr).is_file() {
        usr
    } else {
        format!("/bin/{name}")
    }
}

/// Sends `signal` to all of `targets`, asking for the password at most once
/// for those of other users. Returns how many were not reached.
fn signal_all(targets: &[Held], signal: libc::c_int) -> Result<u32, ActionError> {
    let mut denied = Vec::new();
    let mut failed = 0;
    for target in targets {
        match target.signal(signal) {
            Ok(()) | Err(ActionError::NotFound) => {}
            Err(ActionError::AccessDenied) => denied.push(target),
            Err(_) => failed += 1,
        }
    }
    if denied.is_empty() {
        return Ok(failed);
    }
    // The prompt can stay open for minutes, while the numbers go to other
    // processes. `kill` takes only numbers, so a shell waits for the password
    // and then checks each start time again, right before the signal.
    let mut args = vec![signal.to_string()];
    for target in &denied {
        let Some((_, start, _)) = read_proc_stat_fields(target.pid) else {
            continue;
        };
        args.push(format!("{}:{start}", target.pid));
    }
    // The package brings the script as a file, for which the prompt says in
    // plain words what the password is for.
    if Path::new(HELPER).is_file() {
        run_pkexec(HELPER, &args)?;
    } else {
        let script = ["-c", RECHECK_AND_KILL, "argus"].map(str::to_owned);
        args.splice(0..0, script);
        run_pkexec(&tool("sh"), &args)?;
    }
    Ok(failed)
}

/// Where the package puts the script (`packaging/linux/package.sh`).
const HELPER: &str = "/usr/libexec/argus-linux/end-process";

/// Arguments: the signal, then `pid:start time` of each process. In
/// `/proc/<pid>/stat` the start time is the 20th field after the name, which
/// ends with the last closing parenthesis.
const RECHECK_AND_KILL: &str = include_str!("../../../../packaging/linux/end-process");

pub fn terminate(pid: u32, create_time: ProcessBirthMs, force: bool) -> Result<(), ActionError> {
    let target = Held::open(pid, create_time)?;
    let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
    match signal_all(std::slice::from_ref(&target), signal)? {
        0 => Ok(()),
        _ => Err(ActionError::Failed),
    }
}

/// How long programs get to close by themselves before a tree is ended for good.
const CLOSE_TIME: Duration = Duration::from_millis(1500);

pub fn terminate_tree(
    pid: u32,
    create_time: ProcessBirthMs,
) -> Result<TreeKillReport, ActionError> {
    let root = Held::open(pid, create_time)?;
    let mut children: HashMap<u32, Vec<(u32, u64)>> = HashMap::new();
    for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(child) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        if let Some((parent, start, _)) = read_proc_stat_fields(child) {
            children.entry(parent).or_default().push((child, start));
        }
    }
    let boot = read_boot_time_secs().unwrap_or(0);
    let mut targets = vec![root];
    let mut seen = HashSet::from([pid]);
    let mut failed = 0;
    let mut at = 0;
    while at < targets.len() {
        let parent = targets[at].pid;
        at += 1;
        for &(child, start) in children.get(&parent).into_iter().flatten() {
            if !seen.insert(child) {
                continue;
            }
            match Held::open(child, birth_ms(boot, start)) {
                Ok(child) => targets.push(child),
                Err(ActionError::NotFound) => {}
                // Argus itself, or something the kernel keeps to itself.
                Err(_) => failed += 1,
            }
        }
    }
    failed += signal_all(&targets, libc::SIGTERM)?;
    // What ignores the request is ended without asking again, as ending a
    // tree means all of it. Others' processes were asked with the password
    // already and are not prompted for a second time.
    let deadline = Instant::now() + CLOSE_TIME;
    while Instant::now() < deadline && targets.iter().any(Held::alive) {
        std::thread::sleep(Duration::from_millis(50));
    }
    for target in &targets {
        let _ = target.signal(libc::SIGKILL);
    }
    Ok(TreeKillReport {
        terminated: (targets.len() as u32).saturating_sub(failed),
        failed,
        criticality_unknown: 0,
        service_outdated: false,
    })
}

pub(crate) fn priority_to_nice(priority: Priority) -> i32 {
    match priority {
        Priority::Idle => 19,
        Priority::BelowNormal => 5,
        Priority::Normal => 0,
        Priority::AboveNormal => -5,
        Priority::High => -10,
        Priority::Realtime => -15,
    }
}

pub(crate) fn nice_to_priority(nice: i32) -> Priority {
    if nice >= 15 {
        Priority::Idle
    } else if nice > 0 {
        Priority::BelowNormal
    } else if nice == 0 {
        Priority::Normal
    } else if nice >= -7 {
        Priority::AboveNormal
    } else if nice >= -12 {
        Priority::High
    } else {
        Priority::Realtime
    }
}

pub fn set_priority(
    pid: u32,
    create_time: ProcessBirthMs,
    priority: Priority,
) -> Result<Priority, ActionError> {
    if pid == 0 || pid == 1 {
        return Err(ActionError::Refused);
    }
    verify_pid_instance(pid, create_time)?;
    let nice = priority_to_nice(priority);
    // SAFETY: `setpriority` with `PRIO_PROCESS` and a valid PID has no memory safety preconditions.
    let rc = unsafe { libc::setpriority(libc::PRIO_PROCESS, pid as libc::id_t, nice) };
    if rc != 0 {
        let err = map_errno(io::Error::last_os_error());
        if err == ActionError::AccessDenied {
            let args = ["-n", &nice.to_string(), "-p", &pid.to_string()].map(str::to_owned);
            run_pkexec(&tool("renice"), &args)?;
        } else {
            return Err(err);
        }
    }
    let actual_nice = read_proc_stat_fields(pid)
        .map(|(_, _, n)| n)
        .unwrap_or(nice);
    Ok(nice_to_priority(actual_nice))
}

pub fn set_efficiency_mode(
    pid: u32,
    create_time: ProcessBirthMs,
    on: bool,
) -> Result<(), ActionError> {
    let target = if on { Priority::Idle } else { Priority::Normal };
    set_priority(pid, create_time, target).map(|_| ())
}

pub fn set_suspended(
    pid: u32,
    create_time: ProcessBirthMs,
    suspend: bool,
) -> Result<(), ActionError> {
    let target = Held::open(pid, create_time)?;
    let signal = if suspend {
        libc::SIGSTOP
    } else {
        libc::SIGCONT
    };
    match signal_all(std::slice::from_ref(&target), signal)? {
        0 => Ok(()),
        _ => Err(ActionError::Failed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command};

    fn started(pid: u32) -> ProcessBirthMs {
        let (_, start, _) = read_proc_stat_fields(pid).unwrap();
        birth_ms(read_boot_time_secs().unwrap(), start)
    }

    fn ended(child: &mut Child) -> bool {
        for _ in 0..100 {
            if child.try_wait().unwrap().is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn another_process_with_the_same_number_is_left_alone() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let earlier = ProcessBirthMs(started(child.id()).0 - 3_000);
        assert_eq!(
            terminate(child.id(), earlier, true),
            Err(ActionError::NotFound)
        );
        assert!(child.try_wait().unwrap().is_none());
        terminate(child.id(), started(child.id()), false).unwrap();
        assert!(ended(&mut child));
    }

    #[test]
    fn the_system_and_argus_itself_are_refused() {
        for pid in [0, 1, std::process::id()] {
            assert_eq!(
                terminate(pid, ProcessBirthMs::PENDING, true),
                Err(ActionError::Refused)
            );
        }
    }

    #[test]
    fn a_tree_ends_even_where_a_child_ignores_the_request() {
        let mut child = Command::new("sh")
            .args([
                "-c",
                "sh -c 'trap \"\" TERM; sleep 60 & wait; sleep 60' & wait",
            ])
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let report = terminate_tree(child.id(), started(child.id())).unwrap();
        assert!(report.terminated >= 3, "{}", report.terminated);
        assert_eq!(report.failed, 0);
        assert!(ended(&mut child));
    }

    /// The part that runs with administrator rights, run here without them.
    #[test]
    fn the_start_time_is_checked_again_after_the_password() {
        let mut child = Command::new("sleep").arg("30").spawn().unwrap();
        let (_, start, _) = read_proc_stat_fields(child.id()).unwrap();
        let run = |target: String| {
            Command::new("sh")
                .args(["-c", RECHECK_AND_KILL, "argus", "15", &target])
                .status()
                .unwrap()
        };
        assert!(run(format!("{}:{}", child.id(), start + 1)).success());
        assert!(child.try_wait().unwrap().is_none());
        assert!(run(format!("{}:{start}", child.id())).success());
        assert!(ended(&mut child));
    }
}
