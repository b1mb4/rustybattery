mod freeze;
mod sleep;
mod targets;

pub use freeze::*;
pub use sleep::*;
pub use targets::*;

use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetKind {
    /// User systemd service or scope under `/sys/fs/cgroup/user.slice/...` (can be stopped without root)
    UserUnit,
    /// Running Docker or Podman containers (can be stopped via `docker stop` / `podman stop`)
    Containers,
    /// System daemon under `/sys/fs/cgroup/system.slice/...`
    SystemService,
    /// Linux CPU Power Profile (`powerprofilesctl`, `tuned-adm`, `tlp`, or cpufreq sysfs)
    PowerProfile,
    /// Soft-block Bluetooth via `rfkill` so Bluetooth controller enters deep sleep during s2idle
    BluetoothRadio,
    /// Disable noisy USB/PCIe wakeup triggers in `/proc/acpi/wakeup` for deeper s2idle residency
    AcpiWakeups,
}


#[derive(Debug, Clone)]
pub struct OptimizationTarget {
    pub id: String,
    pub display_name: String,
    pub reason: String,
    pub kind: TargetKind,
    pub unit_names: Vec<String>,
    pub cgroup_paths: Vec<PathBuf>,
    pub memory_mb: f64,
    pub pids_count: u32,
    pub estimated_watts: f64,
    pub selected: bool,
}

#[derive(Debug, Clone)]
pub struct OptimizationReport {
    pub actions_taken: Vec<String>,
    pub failed_actions: Vec<String>,
    pub freed_memory_mb: f64,
    pub stopped_pids: u32,
    pub estimated_watts_saved: f64,
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    #[test]
    fn parses_noisy_acpi_wakeups_while_ignoring_lid_and_power_button() {
        let sample = "\
Device\tS-state\t  Status   Sysfs node
LID0\t  S4\t*enabled   platform:PNP0C0D:00
PWRB\t  S4\t*enabled   platform:PNP0C0C:00
XHC0\t  S4\t*enabled   pci:0000:73:00.3
XHC1\t  S4\t*disabled  pci:0000:73:00.4
NHI1\t  S0\t*enabled   pci:0000:74:00.6
";
        let enabled = parse_noisy_acpi_wakeups(sample, true);
        assert_eq!(
            enabled,
            vec![
                ("XHC0".to_string(), "pci:0000:73:00.3".to_string()),
                ("NHI1".to_string(), "pci:0000:74:00.6".to_string()),
            ]
        );
        let disabled = parse_noisy_acpi_wakeups(sample, false);
        assert_eq!(
            disabled,
            vec![("XHC1".to_string(), "pci:0000:73:00.4".to_string())]
        );
    }

    #[test]
    fn parses_systemd_duration_strings() {
        assert_eq!(parse_systemd_duration_ms("1min 30s"), Some(90_000));
        assert_eq!(parse_systemd_duration_ms("15s"), Some(15_000));
        assert_eq!(parse_systemd_duration_ms("500ms"), Some(500));
        assert_eq!(parse_systemd_duration_ms("1h 2min"), Some(3_720_000));
        assert_eq!(parse_systemd_duration_ms("infinity"), None);
        assert_eq!(parse_systemd_duration_ms(""), None);
    }

    #[test]
    fn graceful_stop_allows_3s_sigterm_handler_to_exit_cleanly() {
        let mut child = Command::new("sh")
            .args([
                "-c",
                "trap 'sleep 3; exit 0' TERM; while true; do sleep 0.1; done",
            ])
            .spawn()
            .expect("spawn sh");
        let pid = child.id() as i32;
        std::thread::sleep(std::time::Duration::from_millis(150));
        let outcome = graceful_stop_pids(&[pid], 6_000);
        let _ = child.wait();
        assert_eq!(outcome, StopOutcome::StoppedCleanly);
    }

    #[test]
    fn graceful_stop_forces_sigkill_when_sigterm_ignored() {
        let mut child = Command::new("sh")
            .args(["-c", "trap '' TERM; while true; do sleep 0.2; done"])
            .spawn()
            .expect("spawn sh");
        let pid = child.id() as i32;
        std::thread::sleep(std::time::Duration::from_millis(150));
        let outcome = graceful_stop_pids(&[pid], 500);
        let _ = child.wait();
        assert!(matches!(outcome, StopOutcome::ForcedKill { .. }));
    }

    #[test]
    fn failed_cgroup_thaw_keeps_unit_in_ownership_file() {
        use std::os::unix::fs::PermissionsExt;

        let uniq = format!(
            "rb_thaw_test_{}_{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        );
        let root = std::env::temp_dir().join(uniq);
        let writable = root.join("writable.scope");
        let readonly = root.join("readonly.scope");
        let vanished = root.join("vanished.scope");
        fs::create_dir_all(&writable).unwrap();
        fs::create_dir_all(&readonly).unwrap();
        fs::write(writable.join("cgroup.freeze"), "1").unwrap();
        let ro_file = readonly.join("cgroup.freeze");
        fs::write(&ro_file, "1").unwrap();
        fs::set_permissions(&ro_file, fs::Permissions::from_mode(0o444)).unwrap();

        let json_path = root.join("rb_frozen_units.json");
        save_owned_frozen_state_to(
            &json_path,
            &OwnedFrozenState {
                cgroups: vec![writable.clone(), readonly.clone(), vanished.clone()],
                pids: Vec::new(),
            },
        );

        let thawed = thaw_owned_state_at(&json_path);
        assert!(thawed.contains(&"writable.scope".to_string()));
        assert_eq!(fs::read_to_string(writable.join("cgroup.freeze")).unwrap(), "0");

        let remaining = load_owned_frozen_state_from(&json_path);
        assert!(!remaining.cgroups.contains(&writable));
        assert!(!remaining.cgroups.contains(&vanished));
        if unsafe { libc::geteuid() } != 0 {
            assert!(remaining.cgroups.contains(&readonly));
        }

        let _ = fs::set_permissions(&ro_file, fs::Permissions::from_mode(0o644));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn parse_systemd_key_value_respects_comments_and_last_override() {
        let cfg = "\
# HibernateDelaySec=1h
[Sleep]
HibernateDelaySec=30min
; HibernateDelaySec=4h
HibernateDelaySec = 2h
";
        assert_eq!(
            parse_systemd_key_value(cfg, "HibernateDelaySec").as_deref(),
            Some("2h")
        );
        assert_eq!(parse_systemd_key_value(cfg, "HandleLidSwitch"), None);
    }

    #[test]
    fn parse_disk_swap_kb_excludes_zram() {
        let swaps = "\
Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority
/dev/zram0                              partition\t8388604\t\t1400000\t\t100
/home/user/D/.hibernate-swapfile        file\t\t16777212\t0\t\t10
";
        assert_eq!(parse_disk_swap_kb(swaps), 16_777_212);

        let zram_only = "\
Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority
/dev/zram0                              partition\t8388604\t\t1400000\t\t100
";
        assert_eq!(parse_disk_swap_kb(zram_only), 0);
    }

    #[test]
    fn generated_sleep_fix_script_contains_delay_and_uninstall() {
        let script = generate_system_sleep_fix_script("2h").unwrap();
        assert!(script.contains("HibernateDelaySec=2h"));
        assert!(script.contains("HandleLidSwitch=suspend-then-hibernate"));
        assert!(script.contains("99-rustybattery-port-power.rules"));
        assert!(script.contains("99-rustybattery-port-suspend"));
        assert!(script.contains("--uninstall"));
        assert!(script.contains("/sys/block/$base_dev/removable"));
    }

    #[test]
    fn hibernate_delay_validator_rejects_shell_injection() {
        assert_eq!(validate_hibernate_delay("").unwrap(), "2h");
        assert_eq!(validate_hibernate_delay("90min").unwrap(), "90min");
        assert_eq!(validate_hibernate_delay("1h 30m").unwrap(), "1h 30m");
        assert!(validate_hibernate_delay("2h; id").is_err());
        assert!(validate_hibernate_delay("2h\nAllowSuspend=no").is_err());
        assert!(validate_hibernate_delay("$(whoami)").is_err());
        assert!(validate_hibernate_delay("10s").is_err());
        assert!(generate_system_sleep_fix_script("2h\"; id #").is_err());
    }

    #[test]
    fn stop_or_kill_protects_core_session_components() {
        for protected in [
            "RustyBattery",
            "GNOME Settings & Session",
            "XDG Desktop Portals",
            "Security, Auth & Keyring",
        ] {
            assert!(stop_or_kill_app(protected).is_err());
        }
    }
}
