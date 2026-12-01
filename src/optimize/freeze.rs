use super::targets::stop_all_containers;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(super) fn read_u64_file(path: &Path) -> u64 {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

/// Checks if a cgroup directory currently has `cgroup.freeze == 1`
pub fn is_cgroup_frozen(dir: &Path) -> bool {
    read_u64_file(&dir.join("cgroup.freeze")) == 1
}

/// Finds all user PIDs in `/proc` matching `target_app_name` (used on non-systemd distros or standalone WMs).
fn find_matching_proc_pids(target_app_name: &str) -> Vec<i32> {
    let mut pids = Vec::new();
    let my_uid = unsafe { libc::getuid() };
    let my_pid = unsafe { libc::getpid() };

    let Ok(entries) = fs::read_dir("/proc") else {
        return pids;
    };

    for entry in entries.flatten() {
        let name = entry.file_name();
        let Ok(pid) = name.to_string_lossy().parse::<i32>() else {
            continue;
        };
        if pid <= 1 || pid == my_pid {
            continue;
        }
        let pid_dir = entry.path();
        // Verify process belongs to current user via /proc/[pid]/status Uid
        let Ok(status_str) = fs::read_to_string(pid_dir.join("status")) else {
            continue;
        };
        let mut proc_uid = u32::MAX;
        for line in status_str.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                if let Some(first) = rest.split_whitespace().next() {
                    proc_uid = first.parse::<u32>().unwrap_or(u32::MAX);
                }
                break;
            }
        }
        if proc_uid != my_uid {
            continue;
        }

        let Ok(comm) = fs::read_to_string(pid_dir.join("comm")) else {
            continue;
        };
        let comm = comm.trim();
        let (app_name, _) = crate::apps::resolve_proc_app_name(&pid_dir, comm);
        if app_name.eq_ignore_ascii_case(target_app_name) {
            pids.push(pid);
        }
    }
    pids
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FrozenPidEntry {
    pub pid: i32,
    pub starttime: u64,
    pub app_name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct OwnedFrozenState {
    pub cgroups: Vec<PathBuf>,
    pub pids: Vec<FrozenPidEntry>,
}

fn owned_frozen_units_path() -> Option<PathBuf> {
    let base = dirs::data_local_dir()?.join("rustybattery");
    let _ = fs::create_dir_all(&base);
    Some(base.join("rb_frozen_units.json"))
}

pub fn load_owned_frozen_state_from(path: &Path) -> OwnedFrozenState {
    let Ok(s) = fs::read_to_string(path) else {
        return OwnedFrozenState::default();
    };
    if let Ok(state) = serde_json::from_str::<OwnedFrozenState>(&s) {
        return state;
    }
    if let Ok(cgroups) = serde_json::from_str::<Vec<PathBuf>>(&s) {
        return OwnedFrozenState {
            cgroups,
            pids: Vec::new(),
        };
    }
    OwnedFrozenState::default()
}

pub(super) fn save_owned_frozen_state_to(path: &Path, state: &OwnedFrozenState) {
    if state.cgroups.is_empty() && state.pids.is_empty() {
        let _ = fs::remove_file(path);
    } else if let Ok(json) = serde_json::to_string(state) {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
            crate::paths::set_private_dir_mode(parent);
        }
        let tmp = crate::paths::unique_temp_sibling(path);
        if fs::write(&tmp, json).is_ok() {
            crate::paths::set_private_file_mode(&tmp);
            if fs::rename(&tmp, path).is_err() {
                let _ = fs::remove_file(&tmp);
            }
        }
    }
}

fn read_proc_starttime(pid: i32) -> Option<u64> {
    if pid <= 1 {
        return None;
    }
    let stat_str = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close_paren = stat_str.rfind(')')?;
    let rest = stat_str.get(close_paren + 2..)?;
    rest.split_whitespace().nth(19)?.parse::<u64>().ok()
}

fn is_pid_alive(pid: i32) -> bool {
    if pid <= 1 {
        return false;
    }
    let Ok(stat_str) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(close_paren) = stat_str.rfind(')') else {
        return false;
    };
    let Some(rest) = stat_str.get(close_paren + 2..) else {
        return false;
    };
    let Some(state) = rest.split_whitespace().next() else {
        return false;
    };
    state != "Z" && state != "X"
}

/// Thaws only the cgroup directories and SIGSTOP fallback PIDs recorded in `state_path`,
/// keeping any unit whose `cgroup.freeze` write failed so ownership is never lost (`N-6`).
pub fn thaw_owned_state_at(state_path: &Path) -> Vec<String> {
    let _lock = crate::paths::AdvisoryLock::acquire(&state_path.with_extension("lock"));
    let state = load_owned_frozen_state_from(state_path);
    if state.cgroups.is_empty() && state.pids.is_empty() {
        return Vec::new();
    }

    let mut thawed = Vec::new();
    let mut remaining_cgroups = Vec::new();
    for dir in state.cgroups {
        let freeze_file = dir.join("cgroup.freeze");
        if !dir.exists() || !freeze_file.exists() {
            continue;
        }
        if read_u64_file(&freeze_file) == 0 {
            continue;
        }
        match fs::write(freeze_file, "0") {
            Ok(_) => {
                let name = dir
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| dir.display().to_string());
                thawed.push(name);
            }
            Err(_) => remaining_cgroups.push(dir),
        }
    }

    let mut remaining_pids = Vec::new();
    for entry in state.pids {
        if read_proc_starttime(entry.pid) == Some(entry.starttime) {
            if unsafe { libc::kill(entry.pid, libc::SIGCONT) } == 0 {
                thawed.push(format!("{} (pid {})", entry.app_name, entry.pid));
            } else if std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
                remaining_pids.push(entry);
            }
        }
    }

    save_owned_frozen_state_to(
        state_path,
        &OwnedFrozenState {
            cgroups: remaining_cgroups,
            pids: remaining_pids,
        },
    );
    thawed
}

/// Thaws only the cgroup directories and PIDs that RustyBattery itself froze (`rb_frozen_units.json`),
/// leaving any cgroups frozen by the user or container tools untouched (`F-3`, `N-6`).
pub fn thaw_owned_user_cgroups() -> Vec<String> {
    owned_frozen_units_path()
        .map(|p| thaw_owned_state_at(&p))
        .unwrap_or_default()
}

fn thaw_slice_recursive(dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut count = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with(".slice") {
            count += thaw_slice_recursive(&path);
            continue;
        }
        let freeze_file = path.join("cgroup.freeze");
        if read_u64_file(&freeze_file) == 1 && fs::write(freeze_file, "0").is_ok() {
            count += 1;
        }
    }
    count
}

/// Force-thaws every frozen cgroup (`cgroup.freeze == 1`) under the current user's systemd slice tree
/// (`battery resume --force-all`).
pub fn thaw_all_user_cgroups() -> usize {
    let owned_count = thaw_owned_user_cgroups().len();
    let uid = unsafe { libc::getuid() };
    let user_base = PathBuf::from(format!(
        "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service"
    ));
    let mut total = owned_count;
    for sub in ["app.slice", "session.slice", "background.slice"] {
        total += thaw_slice_recursive(&user_base.join(sub));
    }
    total
}

/// Freezes (`freeze = true`) or unfreezes (`freeze = false`) an application across all Linux platforms:
/// 1. Uses Linux cgroup v2 `cgroup.freeze` when the app runs in a cgroup scope/service.
/// 2. Falls back to POSIX `SIGSTOP` / `SIGCONT` for standalone processes on non-systemd distros or window managers.
pub fn set_app_frozen(app_name: &str, freeze: bool) -> Result<String> {
    if freeze && crate::guards::is_terminal_ancestor_app(app_name) {
        anyhow::bail!(
            "Refusing to freeze '{app_name}' because it hosts the current terminal session"
        );
    }
    let dirs = find_app_cgroup_dirs(app_name);
    let val = if freeze { "1" } else { "0" };
    let mut count = 0usize;
    let mut last_err = None;
    let state_path = owned_frozen_units_path();
    let _lock = state_path
        .as_deref()
        .and_then(|p| crate::paths::AdvisoryLock::acquire(&p.with_extension("lock")));
    let mut state = state_path
        .as_deref()
        .map(load_owned_frozen_state_from)
        .unwrap_or_default();

    for dir in &dirs {
        let freeze_file = dir.join("cgroup.freeze");
        if freeze_file.exists() {
            match fs::write(freeze_file, val) {
                Ok(_) => {
                    count += 1;
                    if freeze {
                        if !state.cgroups.contains(dir) {
                            state.cgroups.push(dir.clone());
                        }
                    } else {
                        state.cgroups.retain(|p| p != dir);
                    }
                }
                Err(e) => last_err = Some(e),
            }
        }
    }

    if count > 0 {
        if let Some(ref p) = state_path {
            save_owned_frozen_state_to(p, &state);
        }
        let action = if freeze {
            "❄ Frozen (0% CPU Deep Sleep)"
        } else {
            "▶ Resumed"
        };
        return Ok(format!("{action}: {app_name} ({count} cgroup unit(s))"));
    }

    // Fallback: POSIX SIGSTOP / SIGCONT for non-systemd or session-scoped processes
    let pids = find_matching_proc_pids(app_name);
    if !pids.is_empty() {
        let sig = if freeze { libc::SIGSTOP } else { libc::SIGCONT };
        let mut sig_count = 0usize;
        for pid in pids {
            if unsafe { libc::kill(pid, sig) } == 0 {
                sig_count += 1;
                if freeze {
                    if let Some(starttime) = read_proc_starttime(pid) {
                        if !state
                            .pids
                            .iter()
                            .any(|e| e.pid == pid && e.starttime == starttime)
                        {
                            state.pids.push(FrozenPidEntry {
                                pid,
                                starttime,
                                app_name: app_name.to_string(),
                            });
                        }
                    }
                } else {
                    state.pids.retain(|e| e.pid != pid);
                }
            }
        }
        if sig_count > 0 {
            if let Some(ref p) = state_path {
                save_owned_frozen_state_to(p, &state);
            }
            let action = if freeze {
                "❄ Frozen (SIGSTOP 0% CPU)"
            } else {
                "▶ Resumed (SIGCONT)"
            };
            return Ok(format!("{action}: {app_name} ({sig_count} process(es))"));
        }
    }

    if let Some(e) = last_err {
        anyhow::bail!("Permission denied freezing '{app_name}': {e}")
    } else {
        anyhow::bail!("No active user cgroup or process found for '{app_name}'")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    NotRunning,
    StoppedCleanly,
    ForcedKill { waited_secs: u64 },
    Interrupted,
    Failed,
}

/// Parses systemd timespan strings such as `"1min 30s"`, `"15s"`, `"500ms"`, `"250us"`, `"infinity"`.
pub fn parse_systemd_duration_ms(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("infinity") {
        return None;
    }
    let mut total_ms = 0.0_f64;
    let mut parsed_any = false;
    for tok in trimmed.split_whitespace() {
        let split_at = tok
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(tok.len());
        let (num_str, unit) = tok.split_at(split_at);
        let Ok(val) = num_str.parse::<f64>() else {
            return None;
        };
        let mult = match unit {
            "us" => 0.001,
            "ms" => 1.0,
            "s" | "sec" | "secs" | "second" | "seconds" => 1000.0,
            "min" | "m" | "mins" | "minute" | "minutes" => 60_000.0,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600_000.0,
            "d" | "day" | "days" => 86_400_000.0,
            "" => return None,
            _ => return None,
        };
        total_ms += val * mult;
        parsed_any = true;
    }
    if !parsed_any || total_ms <= 0.0 {
        None
    } else {
        Some(total_ms.round() as u64)
    }
}

fn read_unit_timeout_stop_ms(unit_name: &str) -> Option<u64> {
    let out = Command::new("systemctl")
        .args(["--user", "show", "-p", "TimeoutStopUSec", "--value", unit_name])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_systemd_duration_ms(&String::from_utf8_lossy(&out.stdout))
}

/// Gracefully stops a user cgroup unit without blocking PID 1 / daemon shutdown (`N-1`):
/// sends `systemctl --user stop --no-block` (or `SIGTERM` to PIDs), polls `pids.current`
/// up to `TimeoutStopUSec` or `default_grace_ms`, and forces `cgroup.kill`/`SIGKILL` only after timeout.
pub(super) fn graceful_stop_user_cgroup(
    dir: &Path,
    unit_name: &str,
    default_grace_ms: u64,
    use_unit_timeout: bool,
) -> StopOutcome {
    if read_u64_file(&dir.join("pids.current")) == 0 {
        return StopOutcome::NotRunning;
    }
    let effective_grace_ms = if use_unit_timeout
        && (unit_name.ends_with(".service") || unit_name.ends_with(".scope"))
    {
        read_unit_timeout_stop_ms(unit_name)
            .unwrap_or(default_grace_ms)
            .clamp(2_000, 90_000)
    } else {
        default_grace_ms.max(2_000)
    };

    let pids_file = dir.join("cgroup.procs");
    let mut initiated = false;
    if unit_name.ends_with(".service") || unit_name.ends_with(".scope") {
        if let Ok(out) = Command::new("systemctl")
            .args(["--user", "stop", "--no-block", unit_name])
            .output()
        {
            if out.status.success() {
                initiated = true;
            }
        }
    }
    if !initiated {
        if let Ok(procs) = fs::read_to_string(&pids_file) {
            for line in procs.lines() {
                if let Ok(pid) = line.trim().parse::<i32>() {
                    if pid > 1 && unsafe { libc::kill(pid, libc::SIGTERM) } == 0 {
                        initiated = true;
                    }
                }
            }
        }
    }
    if !initiated {
        return StopOutcome::Failed;
    }

    let step_ms = 100u64;
    let steps = (effective_grace_ms / step_ms).max(1);
    for _ in 0..steps {
        if read_u64_file(&dir.join("pids.current")) == 0 {
            return StopOutcome::StoppedCleanly;
        }
        if crate::service::is_stop_requested() {
            return if read_u64_file(&dir.join("pids.current")) == 0 {
                StopOutcome::StoppedCleanly
            } else {
                StopOutcome::Interrupted
            };
        }
        std::thread::sleep(std::time::Duration::from_millis(step_ms));
    }

    if read_u64_file(&dir.join("pids.current")) > 0 {
        let kill_file = dir.join("cgroup.kill");
        if fs::write(kill_file, "1").is_err() {
            if let Ok(procs) = fs::read_to_string(pids_file) {
                for line in procs.lines() {
                    if let Ok(pid) = line.trim().parse::<i32>() {
                        if pid > 1 {
                            unsafe { libc::kill(pid, libc::SIGKILL) };
                        }
                    }
                }
            }
        }
        return StopOutcome::ForcedKill {
            waited_secs: (effective_grace_ms + 500) / 1000,
        };
    }
    StopOutcome::StoppedCleanly
}

/// Gracefully stops standalone PIDs with `SIGTERM`, waits up to `grace_ms`, and falls back to `SIGKILL`.
pub fn graceful_stop_pids(pids: &[i32], grace_ms: u64) -> StopOutcome {
    let mut live = Vec::new();
    for &pid in pids {
        if pid > 1 && unsafe { libc::kill(pid, libc::SIGTERM) } == 0 {
            live.push(pid);
        }
    }
    if live.is_empty() {
        return StopOutcome::Failed;
    }

    let step_ms = 100u64;
    let steps = (grace_ms / step_ms).max(1);
    for _ in 0..steps {
        if !live.iter().any(|&p| is_pid_alive(p)) {
            return StopOutcome::StoppedCleanly;
        }
        if crate::service::is_stop_requested() {
            return if !live.iter().any(|&p| is_pid_alive(p)) {
                StopOutcome::StoppedCleanly
            } else {
                StopOutcome::Interrupted
            };
        }
        std::thread::sleep(std::time::Duration::from_millis(step_ms));
    }

    if live.iter().any(|&p| is_pid_alive(p)) {
        for &pid in &live {
            if is_pid_alive(pid) {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
        return StopOutcome::ForcedKill {
            waited_secs: (grace_ms + 500) / 1000,
        };
    }
    StopOutcome::StoppedCleanly
}

/// Stops / terminates all processes and units belonging to an application across any Linux distro.
pub fn stop_or_kill_app(app_name: &str) -> Result<String> {
    if crate::guards::is_terminal_ancestor_app(app_name) {
        anyhow::bail!(
            "Refusing to stop '{app_name}' because it hosts the current terminal session"
        );
    }
    let lower = app_name.trim().to_lowercase();
    // Safety guard: never kill core display servers, audio servers, session daemons, or RustyBattery itself
    if lower.contains("gnome shell")
        || lower.contains("gnome settings")
        || lower.contains("kde plasma")
        || lower.contains("hyprland")
        || lower.contains("sway")
        || lower.contains("cosmic")
        || lower.contains("window manager")
        || lower.contains("pipewire")
        || lower.contains("pulseaudio")
        || lower.contains("dbus")
        || lower.contains("d-bus")
        || lower.contains("xdg desktop portal")
        || lower.contains("security, auth & keyring")
        || lower.contains("rustybattery")
        || lower.contains("system core")
        || lower.contains("network & wi-fi")
    {
        anyhow::bail!("Protected system/desktop component '{app_name}' cannot be killed");
    }

    if matches!(lower.as_str(), "docker / containers" | "docker" | "podman") {
        let stopped = stop_all_containers();
        return Ok(format!(
            "Stopped running containers & background services ({stopped} stopped)"
        ));
    }

    let grace_ms = crate::autopilot::load_autopilot_config().stop_grace_secs * 1000;
    let dirs = find_app_cgroup_dirs(app_name);
    let mut killed_units = 0usize;
    let mut max_forced_secs: Option<u64> = None;
    let mut system_units_to_stop = Vec::new();

    for dir in &dirs {
        let unit_name = dir
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let dir_str = dir.to_string_lossy();

        if dir_str.contains("/user.slice/") {
            match graceful_stop_user_cgroup(dir, &unit_name, grace_ms, true) {
                StopOutcome::StoppedCleanly => killed_units += 1,
                StopOutcome::ForcedKill { waited_secs } => {
                    killed_units += 1;
                    max_forced_secs = Some(max_forced_secs.unwrap_or(0).max(waited_secs));
                }
                StopOutcome::NotRunning | StopOutcome::Interrupted | StopOutcome::Failed => {}
            }
        } else if dir_str.contains("/system.slice/") {
            system_units_to_stop.push(unit_name);
        }
    }

    if !system_units_to_stop.is_empty() {
        let mut cmd = Command::new("systemctl");
        cmd.args(["stop", "--no-block", "--no-ask-password"]);
        for u in &system_units_to_stop {
            cmd.arg(u);
        }
        if cmd.output().is_ok_and(|out| out.status.success()) {
            killed_units += system_units_to_stop.len();
        } else {
            let mut sudo_cmd = Command::new("sudo");
            sudo_cmd.args(["-n", "systemctl", "stop", "--no-block"]);
            for u in &system_units_to_stop {
                sudo_cmd.arg(u);
            }
            if sudo_cmd.output().is_ok_and(|out| out.status.success()) {
                killed_units += system_units_to_stop.len();
            }
        }
    }

    if killed_units > 0 {
        if let Some(secs) = max_forced_secs {
            return Ok(format!("Stopped '{app_name}' (forced after {secs}s)"));
        }
        return Ok(format!("Stopped '{app_name}'"));
    }

    // Fallback: POSIX SIGTERM -> grace -> SIGKILL via `/proc` for non-systemd distros or standalone WMs
    let pids = find_matching_proc_pids(app_name);
    if !pids.is_empty() {
        match graceful_stop_pids(&pids, grace_ms) {
            StopOutcome::StoppedCleanly => {
                return Ok(format!(
                    "Stopped '{app_name}' ({} process(es))",
                    pids.len()
                ));
            }
            StopOutcome::ForcedKill { waited_secs } => {
                return Ok(format!(
                    "Stopped '{app_name}' ({} process(es), forced after {waited_secs}s)",
                    pids.len()
                ));
            }
            StopOutcome::NotRunning | StopOutcome::Interrupted | StopOutcome::Failed => {}
        }
    }

    anyhow::bail!(
        "Could not stop '{app_name}' (system service may require `sudo systemctl stop`)"
    )
}

fn collect_matching_cgroup_dirs(
    slice_dir: &Path,
    slice_type: &str,
    target_app_name: &str,
    user_rules: &[crate::apps::UserAppRule],
    out: &mut Vec<PathBuf>,
) {
    let Ok(entries) = fs::read_dir(slice_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let unit_name = entry.file_name().to_string_lossy().to_string();
        if unit_name.ends_with(".slice") {
            collect_matching_cgroup_dirs(&path, slice_type, target_app_name, user_rules, out);
            continue;
        }
        if let Some((app_name, _)) =
            crate::apps::normalize_cgroup_unit_with_rules(&unit_name, slice_type, user_rules)
        {
            if app_name.eq_ignore_ascii_case(target_app_name) {
                let pids = read_u64_file(&path.join("pids.current"));
                if pids > 0 {
                    out.push(path);
                }
            }
        }
    }
}

/// Finds all active cgroup directories (`pids.current > 0`) that normalize to `target_app_name`,
/// recursing into nested `.slice` subdirectories.
pub fn find_app_cgroup_dirs(target_app_name: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let user_rules = crate::apps::load_user_app_rules();
    let uid = unsafe { libc::getuid() };
    let user_base = PathBuf::from(format!(
        "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service"
    ));

    for (slice_dir, slice_type) in [
        (user_base.join("app.slice"), "app"),
        (user_base.join("session.slice"), "session"),
        (user_base.join("background.slice"), "background"),
        (PathBuf::from("/sys/fs/cgroup/system.slice"), "system"),
    ] {
        collect_matching_cgroup_dirs(&slice_dir, slice_type, target_app_name, &user_rules, &mut out);
    }
    out
}
