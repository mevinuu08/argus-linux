//! Linux `systemd` service listing and control via `systemctl`.

use std::collections::{HashMap, HashSet};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crate::actions::ActionError;
use crate::services::{ServiceAction, ServiceInfo, StartType};

fn map_start_type(unit_file_state: &str) -> Option<&'static str> {
    match unit_file_state {
        "enabled" | "enabled-runtime" => Some("auto"),
        "static" | "indirect" | "generated" | "transient" | "alias" => Some("manual"),
        "disabled" | "masked" | "masked-runtime" => Some("disabled"),
        _ => None,
    }
}

fn map_state(active: &str, sub: &str) -> &'static str {
    match (active, sub) {
        ("active", "running" | "exited" | "listening" | "mounted" | "plugged") => "running",
        ("activating", _) => "startPending",
        ("deactivating", _) => "stopPending",
        ("reloading", _) => "continuePending",
        ("inactive" | "failed", _) => "stopped",
        ("active", _) => "running",
        _ => "stopped",
    }
}

fn validate_unit_name(name: &str) -> Result<String, ActionError> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed.contains(char::is_whitespace)
        || trimmed.contains('/')
        || trimmed.contains("..")
    {
        return Err(ActionError::Failed);
    }
    if trimmed.ends_with(".service") {
        Ok(trimmed.to_owned())
    } else {
        Ok(format!("{trimmed}.service"))
    }
}

/// The start type of each unit.
type StartTypes = HashMap<String, &'static str>;

fn parse_unit_files(stdout: &str) -> StartTypes {
    let mut map = HashMap::new();
    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        let Some(unit) = parts.next() else {
            continue;
        };
        let Some(state) = parts.next() else {
            continue;
        };
        if let Some(mapped) = map_start_type(state) {
            map.insert(unit.to_owned(), mapped);
        }
    }
    map
}

#[derive(Debug, Default)]
struct UnitShowMeta {
    pid: u32,
    path: Option<Arc<str>>,
    account: Option<Arc<str>>,
}

fn parse_show_output(stdout: &str) -> HashMap<String, UnitShowMeta> {
    let mut map = HashMap::new();
    let mut current_id: Option<String> = None;
    let mut current = UnitShowMeta::default();

    let flush = |id: &mut Option<String>,
                 meta: &mut UnitShowMeta,
                 out: &mut HashMap<String, UnitShowMeta>| {
        if let Some(unit) = id.take() {
            out.insert(unit, std::mem::take(meta));
        }
    };

    for line in stdout.lines() {
        if line.trim().is_empty() {
            flush(&mut current_id, &mut current, &mut map);
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        match key {
            "Id" => {
                if current_id.is_some() {
                    flush(&mut current_id, &mut current, &mut map);
                }
                current_id = Some(val.to_owned());
            }
            "MainPID" => {
                current.pid = val.parse::<u32>().unwrap_or(0);
            }
            "FragmentPath" if !val.is_empty() => {
                current.path = Some(Arc::from(val));
            }
            "User" if !val.is_empty() => {
                current.account = Some(Arc::from(val));
            }
            _ => {}
        }
    }
    flush(&mut current_id, &mut current, &mut map);
    map
}

fn parse_list_units(
    stdout: &str,
    start_types: &HashMap<String, &'static str>,
    show_meta: &HashMap<String, UnitShowMeta>,
) -> Vec<ServiceInfo> {
    let mut services = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut iter = trimmed.split_whitespace();
        let Some(unit) = iter.next() else {
            continue;
        };
        if !unit.ends_with(".service") {
            continue;
        }
        let Some(_load) = iter.next() else {
            continue;
        };
        let Some(active) = iter.next() else {
            continue;
        };
        let Some(sub) = iter.next() else {
            continue;
        };

        // Remainder of line is description.
        let desc = iter.collect::<Vec<_>>().join(" ");
        let state = map_state(active, sub);
        let short_name = unit.strip_suffix(".service").unwrap_or(unit);
        let meta = show_meta.get(unit);

        services.push(ServiceInfo {
            name: short_name.to_owned(),
            display_name: if desc.is_empty() {
                short_name.to_owned()
            } else {
                desc.clone()
            },
            description: if desc.is_empty() {
                None
            } else {
                Some(Arc::from(desc))
            },
            state,
            start_type: start_types.get(unit).copied(),
            pending_start_type: None,
            registry_start_type_allowed: false,
            pid: meta.map_or(0, |m| m.pid),
            path: meta.and_then(|m| m.path.clone()),
            account: meta
                .and_then(|m| m.account.clone())
                .or_else(|| Some(Arc::from("root"))),
            can_stop: state == "running",
            shared: false,
        });
    }
    services.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    services
}

/// Where unit files are, the first one found counting.
const UNIT_FOLDERS: [&str; 5] = [
    "/etc/systemd/system",
    "/run/systemd/system",
    "/usr/local/lib/systemd/system",
    "/usr/lib/systemd/system",
    "/lib/systemd/system",
];

/// A unit's file and what it calls itself. None for a masked one, which is a
/// link to nothing.
fn unit_file(unit: &str) -> Option<(Arc<str>, Option<String>)> {
    let (path, text) = UNIT_FOLDERS.iter().find_map(|folder| {
        let path = format!("{folder}/{unit}");
        std::fs::read_to_string(&path).ok().map(|text| (path, text))
    })?;
    if text.trim().is_empty() {
        return None;
    }
    let description = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("Description="))
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty());
    Some((Arc::from(path), description))
}

/// Adds the installed services systemd does not list: it forgets one soon
/// after it stops, which could then not be started again here. Those that
/// are only started by others appear once they were seen (`seen`).
fn add_unlisted(
    services: &mut Vec<ServiceInfo>,
    start_types: &StartTypes,
    seen: &[ServiceInfo],
    unit_file: impl Fn(&str) -> Option<(Arc<str>, Option<String>)>,
) {
    let listed: HashSet<String> = services.iter().map(|s| s.name.clone()).collect();
    for (unit, start_type) in start_types {
        let Some(name) = unit.strip_suffix(".service") else {
            continue;
        };
        // A template (`name@`) is no service by itself.
        if name.ends_with('@') || listed.contains(name) {
            continue;
        }
        if *start_type == "manual" && !seen.iter().any(|s| s.name == name) {
            continue;
        }
        let Some((path, description)) = unit_file(unit) else {
            continue;
        };
        services.push(ServiceInfo {
            name: name.to_owned(),
            display_name: description.clone().unwrap_or_else(|| name.to_owned()),
            description: description.map(Arc::from),
            state: "stopped",
            start_type: Some(start_type),
            pending_start_type: None,
            registry_start_type_allowed: false,
            pid: 0,
            path: Some(path),
            account: None,
            can_stop: false,
            shared: false,
        });
    }
    services.sort_by_cached_key(|s| s.name.to_lowercase());
}

/// The start types last read, and when.
static START_TYPES: Mutex<Option<(Instant, Arc<StartTypes>)>> = Mutex::new(None);
/// They change rarely, while systemd reads every unit file on disk to tell
/// them. A change made in Argus shows at once (`set_start_type`).
const START_TYPES_FOR: Duration = Duration::from_secs(60);

fn start_types() -> Arc<StartTypes> {
    let mut last = START_TYPES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((read, types)) = &*last
        && read.elapsed() < START_TYPES_FOR
    {
        return Arc::clone(types);
    }
    let output = Command::new("systemctl")
        .args([
            "list-unit-files",
            "--type=service",
            "--no-pager",
            "--no-legend",
        ])
        .output()
        .ok()
        .filter(|output| output.status.success());
    let Some(output) = output else {
        return Arc::default();
    };
    let types = Arc::new(parse_unit_files(&String::from_utf8_lossy(&output.stdout)));
    *last = Some((Instant::now(), Arc::clone(&types)));
    types
}

/// The services last read, and when.
struct Listed {
    at: Instant,
    /// When a service last started or ended (`services_changed`).
    changed: Option<SystemTime>,
    services: Vec<ServiceInfo>,
}

static LISTED: Mutex<Option<Listed>> = Mutex::new(None);
/// For what leaves no trace in the control groups, such as a new unit.
const LISTED_FOR: Duration = Duration::from_secs(15);

/// systemd makes a control group as a service starts and removes it as the
/// service ends, which the folder that holds them keeps the time of.
fn services_changed() -> Option<SystemTime> {
    std::fs::metadata("/sys/fs/cgroup/system.slice")
        .and_then(|folder| folder.modified())
        .ok()
}

/// Whether the list still stands: nothing started or ended since, and
/// nothing was about to.
fn still_stands(last: &Listed, changed: Option<SystemTime>) -> bool {
    changed.is_some()
        && last.changed == changed
        && last.at.elapsed() < LISTED_FOR
        && !last.services.iter().any(|s| s.state.ends_with("Pending"))
}

/// Has the next `list` read everything again, after a change made here.
fn forget_listed() {
    if let Some(last) = &mut *LISTED.lock().unwrap_or_else(|e| e.into_inner()) {
        last.changed = None;
    }
    *START_TYPES.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

pub fn list() -> Result<Vec<ServiceInfo>, ActionError> {
    // How systemd has programs tell (`sd_booted`). Under another service
    // manager, as in most containers, there are none to list.
    if !std::path::Path::new("/run/systemd/system").is_dir() {
        return Ok(Vec::new());
    }
    // Read before the services: a change meanwhile has them read again.
    let changed = services_changed();
    let mut last = LISTED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(last) = last.as_ref().filter(|last| still_stands(last, changed)) {
        return Ok(last.services.clone());
    }
    let seen = last.take().map_or_else(Vec::new, |last| last.services);
    let services = read_services(&seen)?;
    *last = Some(Listed {
        at: Instant::now(),
        changed,
        services: services.clone(),
    });
    Ok(services)
}

fn read_services(seen: &[ServiceInfo]) -> Result<Vec<ServiceInfo>, ActionError> {
    let units_out = Command::new("systemctl")
        .args([
            "list-units",
            "--type=service",
            "--all",
            "--no-pager",
            "--no-legend",
            "--plain",
        ])
        .output()
        .map_err(|_| ActionError::Failed)?;

    if !units_out.status.success() {
        return Err(ActionError::Failed);
    }

    let units_stdout = String::from_utf8_lossy(&units_out.stdout);
    let start_types = start_types();

    // Collect running/active unit names to fetch MainPID, User, FragmentPath in one call.
    let active_units: Vec<&str> = units_stdout
        .lines()
        .filter_map(|line| {
            let mut it = line.split_whitespace();
            let unit = it.next()?;
            let _load = it.next()?;
            let active = it.next()?;
            if unit.ends_with(".service") && active == "active" {
                Some(unit)
            } else {
                None
            }
        })
        .collect();

    let show_meta = if !active_units.is_empty() {
        let mut cmd = Command::new("systemctl");
        cmd.args([
            "show",
            "--no-pager",
            "--property=Id,MainPID,FragmentPath,User",
        ]);
        cmd.args(&active_units);
        cmd.output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| parse_show_output(&String::from_utf8_lossy(&o.stdout)))
            .unwrap_or_default()
    } else {
        HashMap::new()
    };

    let mut services = parse_list_units(&units_stdout, &start_types, &show_meta);
    add_unlisted(&mut services, &start_types, seen, unit_file);
    Ok(services)
}

fn run_systemctl(args: &[&str]) -> Result<(), ActionError> {
    let out = Command::new("systemctl")
        .args(args)
        // From a terminal it would ask for the password there.
        .stdin(Stdio::null())
        .output()
        .map_err(|_| ActionError::Failed)?;

    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("access denied")
        || lower.contains("interactive authentication required")
        || lower.contains("permission denied")
        || lower.contains("authentication is required")
    {
        Err(ActionError::AccessDenied)
    } else if lower.contains("not found") || lower.contains("not loaded") {
        Err(ActionError::NotFound)
    } else {
        Err(ActionError::Failed)
    }
}

fn run_systemctl_with_elevation(verb: &str, unit: &str) -> Result<(), ActionError> {
    match run_systemctl(&[verb, "--no-ask-password", unit]) {
        Err(ActionError::AccessDenied) => {
            let has_gui = std::env::var_os("DISPLAY").is_some()
                || std::env::var_os("WAYLAND_DISPLAY").is_some();
            if !has_gui {
                return Err(ActionError::AccessDenied);
            }
            // The desktop asks for the password and names the service.
            if matches!(verb, "start" | "stop" | "restart") {
                return run_systemctl(&[verb, unit]);
            }
            // Asks once, where systemctl would for each of its steps.
            if !std::path::Path::new("/usr/bin/pkexec").is_file() {
                return Err(ActionError::AccessDenied);
            }
            let output = Command::new("/usr/bin/pkexec")
                .args(["/usr/bin/systemctl", verb, unit])
                .output()
                .map_err(|_| ActionError::AccessDenied)?;
            if output.status.success() {
                Ok(())
            } else if matches!(output.status.code(), Some(126 | 127)) {
                Err(ActionError::AccessDenied)
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
                if stderr.contains("not found") || stderr.contains("not loaded") {
                    Err(ActionError::NotFound)
                } else if stderr.contains("access denied") || stderr.contains("permission denied") {
                    Err(ActionError::AccessDenied)
                } else {
                    Err(ActionError::Failed)
                }
            }
        }
        other => other,
    }
}

pub fn control(name: &str, action: ServiceAction) -> Result<(), ActionError> {
    let unit = validate_unit_name(name)?;
    let verb = match action {
        ServiceAction::Start => "start",
        ServiceAction::Stop => "stop",
        ServiceAction::Restart => "restart",
    };
    let result = run_systemctl_with_elevation(verb, &unit);
    forget_listed();
    result
}

pub fn set_start_type(name: &str, start_type: StartType) -> Result<(), ActionError> {
    let unit = validate_unit_name(name)?;
    let verb = match start_type {
        StartType::Auto | StartType::AutoDelayed => "enable",
        StartType::Manual | StartType::Disabled => "disable",
    };
    let result = run_systemctl_with_elevation(verb, &unit);
    forget_listed();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_is_read_again_once_a_service_starts_or_ends() {
        let units = "a.service loaded active running A\n";
        let mut listed = Listed {
            at: Instant::now(),
            changed: Some(SystemTime::UNIX_EPOCH),
            services: parse_list_units(units, &HashMap::new(), &HashMap::new()),
        };
        assert!(still_stands(&listed, Some(SystemTime::UNIX_EPOCH)));
        assert!(!still_stands(&listed, Some(SystemTime::now())));
        // Without control groups nothing tells of a change.
        listed.changed = None;
        assert!(!still_stands(&listed, None));
        listed.changed = Some(SystemTime::UNIX_EPOCH);
        listed.services[0].state = "startPending";
        assert!(!still_stands(&listed, Some(SystemTime::UNIX_EPOCH)));
    }

    #[test]
    fn parses_systemctl_outputs_into_service_info() {
        let unit_files = "\
ssh.service enabled enabled
cron.service enabled enabled
cups.service disabled enabled
systemd-journald.service static -
";
        let units = "\
ssh.service loaded active running OpenBSD Secure Shell server
cups.service loaded inactive dead CUPS Scheduler
systemd-journald.service loaded active running Journal Service
";
        let show = "\
Id=ssh.service
MainPID=1024
FragmentPath=/usr/lib/systemd/system/ssh.service
User=

Id=systemd-journald.service
MainPID=412
FragmentPath=/usr/lib/systemd/system/systemd-journald.service
User=root
";
        let st = parse_unit_files(unit_files);
        let meta = parse_show_output(show);
        let list = parse_list_units(units, &st, &meta);

        assert_eq!(list.len(), 3);
        let ssh = list.iter().find(|s| s.name == "ssh").unwrap();
        assert_eq!(ssh.state, "running");
        assert_eq!(ssh.start_type, Some("auto"));
        assert_eq!(ssh.pid, 1024);
        assert_eq!(
            ssh.path.as_deref(),
            Some("/usr/lib/systemd/system/ssh.service")
        );
        assert!(ssh.can_stop);

        let cups = list.iter().find(|s| s.name == "cups").unwrap();
        assert_eq!(cups.state, "stopped");
        assert_eq!(cups.start_type, Some("disabled"));
        assert_eq!(cups.pid, 0);
        assert!(!cups.can_stop);
    }

    #[test]
    fn a_stopped_service_stays_in_the_list() {
        let types = parse_unit_files(
            "upower.service disabled enabled\nssh.service enabled enabled\n\
             seen.service static -\nhelper.service static -\n\
             getty@.service enabled enabled\ngone.service masked enabled\n",
        );
        let file = |unit: &str| {
            (unit != "gone.service").then(|| (Arc::from(unit), Some(format!("About {unit}"))))
        };
        let seen = parse_list_units(
            "seen.service loaded active running Seen\n",
            &types,
            &HashMap::new(),
        );
        let mut services = parse_list_units(
            "ssh.service loaded active running SSH\n",
            &types,
            &HashMap::new(),
        );
        add_unlisted(&mut services, &types, &seen, file);
        let names: Vec<_> = services.iter().map(|s| (&*s.name, s.state)).collect();
        assert_eq!(
            names,
            [
                ("seen", "stopped"),
                ("ssh", "running"),
                ("upower", "stopped")
            ]
        );
        assert_eq!(services[2].display_name, "About upower.service");
    }

    #[test]
    fn validates_unit_names() {
        assert_eq!(validate_unit_name("ssh").unwrap(), "ssh.service");
        assert_eq!(validate_unit_name("ssh.service").unwrap(), "ssh.service");
        assert!(validate_unit_name("--flag").is_err());
        assert!(validate_unit_name("../etc").is_err());
        assert!(validate_unit_name("bad unit").is_err());
    }
}
