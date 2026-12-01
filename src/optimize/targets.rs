use super::freeze::{graceful_stop_user_cgroup, read_u64_file, StopOutcome};
use super::sleep::{disable_noisy_acpi_wakeups, scan_noisy_acpi_wakeups};
use super::{OptimizationReport, OptimizationTarget, TargetKind};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Scans the system for unused/underused background services, containers, and power settings
/// across all Linux distributions (Ubuntu, Fedora, Arch, Debian, openSUSE, NixOS, etc.).
pub fn scan_optimization_targets(current_power_w: f64) -> Vec<OptimizationTarget> {
    let mut targets = Vec::new();
    let uid = unsafe { libc::getuid() };
    let user_base = PathBuf::from(format!(
        "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service"
    ));

    // 1. Check Docker & Podman Containers
    let mut container_units = Vec::new();
    let mut container_paths = Vec::new();
    let mut container_mem_bytes = 0u64;
    let mut container_pids = 0u32;

    if let Ok(entries) = fs::read_dir("/sys/fs/cgroup/system.slice") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if (name.starts_with("docker-") || name.starts_with("libpod-"))
                && name.ends_with(".scope")
            {
                let path = entry.path();
                let pids = read_u64_file(&path.join("pids.current")) as u32;
                if pids > 0 {
                    container_mem_bytes += read_u64_file(&path.join("memory.current"));
                    container_pids += pids;
                    container_units.push(name);
                    container_paths.push(path);
                }
            }
        }
    }
    for sub in ["app.slice/docker-desktop.service", "user.slice/podman.service"] {
        let dir = user_base.join(sub);
        if dir.exists() {
            let pids = read_u64_file(&dir.join("pids.current")) as u32;
            if pids > 0 {
                container_mem_bytes += read_u64_file(&dir.join("memory.current"));
                container_pids += pids;
                if let Some(f) = dir.file_name() {
                    container_units.push(f.to_string_lossy().to_string());
                }
                container_paths.push(dir);
            }
        }
    }

    if container_pids > 0 {
        let mem_mb = (container_mem_bytes as f64) / (1024.0 * 1024.0);
        let est_w = (current_power_w * 0.28).clamp(1.8, 5.5);
        targets.push(OptimizationTarget {
            id: "containers".to_string(),
            display_name: format!(
                "Docker / Podman Containers ({} running)",
                container_units
                    .iter()
                    .filter(|u| u.starts_with("docker-") || u.starts_with("libpod-"))
                    .count()
                    .max(1)
            ),
            reason: "Heavy background containers & virtualized services draining CPU & RAM"
                .to_string(),
            kind: TargetKind::Containers,
            unit_names: container_units,
            cgroup_paths: container_paths,
            memory_mb: mem_mb,
            pids_count: container_pids,
            estimated_watts: est_w,
            selected: false,
        });
    }

    // 2. Check User Background Hogs across GNOME, KDE Plasma, Ubuntu, Arch, Fedora (No root needed!)
    let user_candidates: &[(&str, &str, &[&str], &str, f64)] = &[
        (
            "gui-store-updater",
            "Desktop Software Store Updater",
            &[
                "app.slice/gnome-software.service",
                "app.slice/plasma-discover.service",
                "app.slice/snap-store.service",
            ],
            "Background package/flatpak/snap store checker holding RAM & wakeups",
            0.35,
        ),
        (
            "file-indexer",
            "Desktop File Indexer (Tracker/LocalSearch/Baloo)",
            &[
                "background.slice/localsearch-3.service",
                "background.slice/tracker-miner-fs-3.service",
                "background.slice/tracker-extract-3.service",
                "background.slice/kde-baloo.service",
            ],
            "Background disk & file content indexing daemon",
            0.40,
        ),
        (
            "pim-sync",
            "Background Calendar & Mail Sync (Evolution/Akonadi)",
            &[
                "app.slice/evolution-alarm-notify.service",
                "app.slice/evolution-calendar-factory.service",
                "app.slice/evolution-addressbook-factory.service",
                "app.slice/evolution-source-registry.service",
            ],
            "Background calendar/contacts sync daemons running when mail app is closed",
            0.25,
        ),
        (
            "crash-applet",
            "Crash Notification Applet",
            &[
                "app.slice/dbus-:1.2-org.freedesktop.problems.applet@0.service",
                "app.slice/apport-gtk.service",
            ],
            "Background crash notification monitor",
            0.10,
        ),
    ];

    for &(id, title, rel_paths, reason, est_w) in user_candidates {
        let mut unit_names = Vec::new();
        let mut cgroup_paths = Vec::new();
        let mut mem_bytes = 0u64;
        let mut pids = 0u32;

        for rel in rel_paths {
            let full = user_base.join(rel);
            if full.exists() {
                let p = read_u64_file(&full.join("pids.current")) as u32;
                if p > 0 {
                    pids += p;
                    mem_bytes += read_u64_file(&full.join("memory.current"));
                    if let Some(fname) = full.file_name() {
                        unit_names.push(fname.to_string_lossy().to_string());
                    }
                    cgroup_paths.push(full);
                }
            }
        }

        if pids > 0 {
            targets.push(OptimizationTarget {
                id: id.to_string(),
                display_name: title.to_string(),
                reason: reason.to_string(),
                kind: TargetKind::UserUnit,
                unit_names,
                cgroup_paths,
                memory_mb: (mem_bytes as f64) / (1024.0 * 1024.0),
                pids_count: pids,
                estimated_watts: est_w,
                selected: false,
            });
        }
    }

    // Check dynamic user scopes in app.slice (like KDE Connect)
    if let Ok(entries) = fs::read_dir(user_base.join("app.slice")) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let path = entry.path();
            let pids = read_u64_file(&path.join("pids.current")) as u32;
            if pids == 0 {
                continue;
            }
            let mem_mb = (read_u64_file(&path.join("memory.current")) as f64) / (1024.0 * 1024.0);
            if name.contains("kdeconnect") {
                targets.push(OptimizationTarget {
                    id: "kdeconnect".to_string(),
                    display_name: "KDE Connect Daemon".to_string(),
                    reason: "Background network discovery & phone sync daemon".to_string(),
                    kind: TargetKind::UserUnit,
                    unit_names: vec![name],
                    cgroup_paths: vec![path],
                    memory_mb: mem_mb,
                    pids_count: pids,
                    estimated_watts: 0.25,
                    selected: true,
                });
            }
        }
    }

    // 3. Check System Background Daemons across all Linux distros (`/sys/fs/cgroup/system.slice`)
    let sys_candidates: &[(&str, &str, &[&str], &str, f64)] = &[
        (
            "prometheus",
            "Prometheus & Alertmanager",
            &["prometheus.service", "alertmanager.service"],
            "Time-series metrics server continuously scraping and writing to disk",
            0.85,
        ),
        (
            "ollama",
            "Ollama Local LLM Server",
            &["ollama.service"],
            "Background local AI inference server",
            0.55,
        ),
        (
            "sql-db",
            "Local Database Server (MySQL/PostgreSQL/Redis/Mongo)",
            &[
                "mysqld.service",
                "mariadb.service",
                "postgresql.service",
                "redis.service",
                "redis-server.service",
                "mongod.service",
            ],
            "Background database daemon running continuous worker threads",
            0.45,
        ),
        (
            "pkg-daemon",
            "Background Package Daemon (PackageKit/DNF/Unattended-Upgrades)",
            &[
                "packagekit.service",
                "dnf5daemon-server.service",
                "unattended-upgrades.service",
                "fwupd.service",
            ],
            "Idle package manager background service",
            0.15,
        ),
        (
            "crash-daemon",
            "System Crash Watchers (ABRT / Apport / Whoopsie)",
            &[
                "abrtd.service",
                "abrt-journal-core.service",
                "abrt-oops.service",
                "abrt-xorg.service",
                "apport.service",
                "whoopsie.service",
            ],
            "System crash dump monitoring daemons",
            0.15,
        ),
        (
            "pcscd",
            "Smartcard Reader Daemon (pcscd)",
            &["pcscd.service"],
            "Smartcard hardware polling service",
            0.15,
        ),
        (
            "modemmanager",
            "Cellular ModemManager",
            &["ModemManager.service"],
            "WWAN/Cellular modem polling service (unused on Wi-Fi laptops)",
            0.15,
        ),
    ];

    let sys_base = Path::new("/sys/fs/cgroup/system.slice");
    for &(id, title, units, reason, est_w) in sys_candidates {
        let mut active_units = Vec::new();
        let mut cgroup_paths = Vec::new();
        let mut mem_bytes = 0u64;
        let mut pids = 0u32;

        for &u in units {
            let full = sys_base.join(u);
            if full.exists() {
                let p = read_u64_file(&full.join("pids.current")) as u32;
                if p > 0 {
                    pids += p;
                    mem_bytes += read_u64_file(&full.join("memory.current"));
                    active_units.push(u.to_string());
                    cgroup_paths.push(full);
                }
            }
        }

        if pids > 0 {
            targets.push(OptimizationTarget {
                id: id.to_string(),
                display_name: title.to_string(),
                reason: reason.to_string(),
                kind: TargetKind::SystemService,
                unit_names: active_units,
                cgroup_paths,
                memory_mb: (mem_bytes as f64) / (1024.0 * 1024.0),
                pids_count: pids,
                estimated_watts: est_w,
                selected: false,
            });
        }
    }

    // 4. Check CPU Energy Performance Preference / Power Profile across Linux platforms
    let epp = fs::read_to_string(
        "/sys/devices/system/cpu/cpu0/cpufreq/energy_performance_preference",
    )
    .or_else(|_| fs::read_to_string("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor"))
    .unwrap_or_default()
    .trim()
    .to_string();

    if !epp.is_empty() && epp != "power" && epp != "powersave" {
        targets.push(OptimizationTarget {
            id: "power-profile".to_string(),
            display_name: format!("CPU Power Profile (currently '{epp}' → 'powersave')"),
            reason: "Switch Linux power profile (powerprofilesctl / tuned / TLP) to 'powersave' for lower CPU voltage".to_string(),
            kind: TargetKind::PowerProfile,
            unit_names: vec!["powersave".to_string()],
            cgroup_paths: Vec::new(),
            memory_mb: 0.0,
            pids_count: 0,
            estimated_watts: 1.50,
            selected: true,
        });
    }

    // 5. Check Bluetooth radio for s2idle sleep drain reduction
    if crate::autopilot::is_bluetooth_unblocked() {
        targets.push(OptimizationTarget {
            id: "bluetooth-rfkill".to_string(),
            display_name: "Bluetooth Radio (soft-block via rfkill for s2idle)".to_string(),
            reason: "Turn off Bluetooth controller so it cannot prevent deep S0ix sleep residency".to_string(),
            kind: TargetKind::BluetoothRadio,
            unit_names: vec!["bluetooth".to_string()],
            cgroup_paths: Vec::new(),
            memory_mb: 0.0,
            pids_count: 0,
            estimated_watts: 0.45,
            selected: true,
        });
    }

    // 6. Check noisy ACPI USB/PCIe wakeup triggers that disturb s2idle
    let noisy_wakeups = scan_noisy_acpi_wakeups();
    if !noisy_wakeups.is_empty() {
        let dev_names: Vec<String> = noisy_wakeups.into_iter().map(|(d, _)| d).collect();
        targets.push(OptimizationTarget {
            id: "acpi-wakeups".to_string(),
            display_name: format!(
                "s2idle USB/PCI Wakeup Hygiene ({} noisy triggers: {})",
                dev_names.len(),
                dev_names.join(", ")
            ),
            reason: "Opt-in: disable XHC/NHI/GPP ACPI wakeups (note: may disable external USB keyboard wake)".to_string(),
            kind: TargetKind::AcpiWakeups,
            unit_names: dev_names,
            cgroup_paths: Vec::new(),
            memory_mb: 0.0,
            pids_count: 0,
            estimated_watts: 0.85,
            selected: false,
        });
    }

    targets
}

fn stop_containers_for(runtime: &str, docker_host: Option<&str>) -> usize {
    let mut ps = Command::new(runtime);
    ps.args(["ps", "-q"]);
    if let Some(host) = docker_host {
        ps.env("DOCKER_HOST", host);
    }
    let Ok(out) = ps.output() else {
        return 0;
    };
    if !out.status.success() {
        return 0;
    }
    let ids: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if ids.is_empty() {
        return 0;
    }
    let mut stop_cmd = Command::new(runtime);
    stop_cmd.args(["stop", "-t", "2"]);
    if let Some(host) = docker_host {
        stop_cmd.env("DOCKER_HOST", host);
    }
    for id in &ids {
        stop_cmd.arg(id);
    }
    if stop_cmd.output().is_ok_and(|res| res.status.success()) {
        ids.len()
    } else {
        0
    }
}

pub(super) fn stop_all_containers() -> usize {
    let mut stopped_count = 0usize;

    // 1. Try Docker (default context first, then system unix:///var/run/docker.sock fallback
    //    in case a stale Docker Desktop context points at a missing desktop socket) and Podman.
    let docker_default = stop_containers_for("docker", None);
    stopped_count += docker_default;
    if docker_default == 0 && Path::new("/var/run/docker.sock").exists() {
        stopped_count += stop_containers_for("docker", Some("unix:///var/run/docker.sock"));
    }
    stopped_count += stop_containers_for("podman", None);

    // 2. Also stop user-level docker-desktop.service gracefully if running
    let _ = Command::new("systemctl")
        .args(["--user", "stop", "--no-block", "docker-desktop.service"])
        .output();

    stopped_count
}

/// Executes the selected optimization targets and returns a summary report.
pub fn execute_optimizations(targets: &[OptimizationTarget]) -> OptimizationReport {
    let mut actions_taken = Vec::new();
    let mut failed_actions = Vec::new();
    let mut freed_memory_mb = 0.0;
    let mut stopped_pids = 0u32;
    let mut estimated_watts_saved = 0.0;
    let grace_ms = (crate::autopilot::load_autopilot_config().stop_grace_secs * 1000)
        .clamp(2_000, 30_000);

    let mut system_units_to_stop: Vec<String> = Vec::new();
    let mut system_targets_meta: Vec<&OptimizationTarget> = Vec::new();

    for t in targets.iter().filter(|t| t.selected) {
        match t.kind {
            TargetKind::UserUnit => {
                let mut ok = false;
                let mut forced_secs: Option<u64> = None;
                if t.cgroup_paths.is_empty() {
                    for unit in &t.unit_names {
                        if let Ok(out) = Command::new("systemctl")
                            .args(["--user", "stop", "--no-block", unit])
                            .output()
                        {
                            if out.status.success() {
                                ok = true;
                            }
                        }
                    }
                } else {
                    for path in &t.cgroup_paths {
                        let uname = path
                            .file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_default();
                        match graceful_stop_user_cgroup(path, &uname, grace_ms, false) {
                            StopOutcome::StoppedCleanly => ok = true,
                            StopOutcome::ForcedKill { waited_secs } => {
                                ok = true;
                                forced_secs = Some(forced_secs.unwrap_or(0).max(waited_secs));
                            }
                            StopOutcome::NotRunning | StopOutcome::Interrupted | StopOutcome::Failed => {}
                        }
                    }
                }
                if ok {
                    freed_memory_mb += t.memory_mb;
                    stopped_pids += t.pids_count;
                    estimated_watts_saved += t.estimated_watts;
                    let forced_note = forced_secs
                        .map(|s| format!(" (forced after {s}s)"))
                        .unwrap_or_default();
                    actions_taken.push(format!(
                        "Stopped {} ({:.0} MB RAM, {} threads){forced_note}",
                        t.display_name, t.memory_mb, t.pids_count
                    ));
                } else {
                    failed_actions.push(format!("Could not stop {}", t.display_name));
                }
            }
            TargetKind::Containers => {
                let n = stop_all_containers();
                if n > 0 {
                    freed_memory_mb += t.memory_mb;
                    stopped_pids += t.pids_count;
                    estimated_watts_saved += t.estimated_watts;
                    actions_taken.push(format!(
                        "Stopped {} container(s) ({:.0} MB RAM freed, ~{:.1} W saved estimate)",
                        n, t.memory_mb, t.estimated_watts
                    ));
                } else {
                    system_units_to_stop.push("docker.service".to_string());
                    system_units_to_stop.push("docker.socket".to_string());
                    system_targets_meta.push(t);
                }
            }
            TargetKind::SystemService => {
                for u in &t.unit_names {
                    system_units_to_stop.push(u.clone());
                }
                system_targets_meta.push(t);
            }
            TargetKind::PowerProfile => match crate::power::set_power_profile(true) {
                Ok(note) => {
                    estimated_watts_saved += t.estimated_watts;
                    actions_taken.push(format!(
                        "Switched Linux CPU power profile ({note}, ~1.5 W saved estimate)"
                    ));
                }
                Err(e) => {
                    failed_actions.push(e.to_string());
                }
            },
            TargetKind::BluetoothRadio => {
                if crate::autopilot::set_bluetooth_blocked(true) {
                    estimated_watts_saved += t.estimated_watts;
                    actions_taken.push(
                        "Soft-blocked Bluetooth radio via rfkill (~0.45 W saved & deeper s2idle)"
                            .to_string(),
                    );
                } else {
                    failed_actions.push("Failed to run `rfkill block bluetooth`".to_string());
                }
            }
            TargetKind::AcpiWakeups => match disable_noisy_acpi_wakeups(&t.unit_names) {
                Ok(n) => {
                    estimated_watts_saved += t.estimated_watts;
                    actions_taken.push(format!(
                        "Disabled {n} noisy ACPI wakeup trigger(s) ({}) for deeper s2idle",
                        t.unit_names.join(", ")
                    ));
                }
                Err(e) => {
                    failed_actions.push(e.to_string());
                }
            },
        }
    }

    if !system_units_to_stop.is_empty() {
        let mut cmd = Command::new("systemctl");
        cmd.args(["stop", "--no-block", "--no-ask-password"]);
        for u in &system_units_to_stop {
            cmd.arg(u);
        }
        let stopped_ok = cmd.output().is_ok_and(|o| o.status.success());

        if stopped_ok {
            for t in system_targets_meta {
                freed_memory_mb += t.memory_mb;
                stopped_pids += t.pids_count;
                estimated_watts_saved += t.estimated_watts;
                actions_taken.push(format!(
                    "Stopped {} ({:.0} MB RAM, ~{:.1} W saved)",
                    t.display_name, t.memory_mb, t.estimated_watts
                ));
            }
        } else {
            let mut sudo_cmd = Command::new("sudo");
            sudo_cmd.args(["-n", "systemctl", "stop", "--no-block"]);
            for u in &system_units_to_stop {
                sudo_cmd.arg(u);
            }
            if sudo_cmd.output().is_ok_and(|o| o.status.success()) {
                for t in system_targets_meta {
                    freed_memory_mb += t.memory_mb;
                    stopped_pids += t.pids_count;
                    estimated_watts_saved += t.estimated_watts;
                    actions_taken.push(format!(
                        "Stopped {} ({:.0} MB RAM, ~{:.1} W saved)",
                        t.display_name, t.memory_mb, t.estimated_watts
                    ));
                }
            } else {
                let units_joined = system_units_to_stop.join(" ");
                failed_actions.push(format!(
                    "System services need sudo: run `sudo systemctl stop {units_joined}`"
                ));
            }
        }
    }

    OptimizationReport {
        actions_taken,
        failed_actions,
        freed_memory_mb,
        stopped_pids,
        estimated_watts_saved,
    }
}

