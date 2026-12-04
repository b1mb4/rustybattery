mod attribution;
mod classify;
mod focus;

pub use attribution::*;
pub use classify::*;
pub use focus::*;

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    /// Hardware RAPL package energy measured; per-app split modelled by cgroup CPU share.
    MeasuredTotalModelledSplit,
    /// Software CPU-share model using calibrated or default Watts-per-core.
    #[default]
    Modelled,
    /// Heuristic estimate (display backlight or unattributed idle/hardware floor).
    Estimated,
}

impl Confidence {
    pub fn as_str(&self) -> &'static str {
        match self {
            Confidence::MeasuredTotalModelledSplit => "measured_total_modelled_split",
            Confidence::Modelled => "modelled",
            Confidence::Estimated => "estimated",
        }
    }

    pub fn display_label(&self) -> &'static str {
        match self {
            Confidence::MeasuredTotalModelledSplit => "measured total, modelled split",
            Confidence::Modelled => "modelled",
            Confidence::Estimated => "estimated",
        }
    }

    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_lowercase().as_str() {
            "measured_total_modelled_split" | "measured" => Self::MeasuredTotalModelledSplit,
            "estimated" => Self::Estimated,
            _ => Self::Modelled,
        }
    }

    fn rank(self) -> u8 {
        match self {
            Self::Estimated => 0,
            Self::Modelled => 1,
            Self::MeasuredTotalModelledSplit => 2,
        }
    }

    pub fn worst(self, other: Self) -> Self {
        if self.rank() <= other.rank() {
            self
        } else {
            other
        }
    }
}

impl std::fmt::Display for Confidence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.display_label())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Focus {
    Known(HashSet<String>),
    Unknown,
}

impl Focus {
    pub fn contains(&self, app_name: &str) -> bool {
        match self {
            Focus::Known(set) => set.contains(app_name),
            Focus::Unknown => false,
        }
    }

    pub fn is_unknown(&self) -> bool {
        matches!(self, Focus::Unknown)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawAppCounter {
    pub app_name: String,
    pub category: String,
    pub unit_hint: String,
    pub usage_usec: u64,
    pub user_usec: u64,
    pub system_usec: u64,
    pub memory_bytes: u64,
    pub pids_count: u32,
    pub is_frozen: bool,
    pub is_focused: bool,
    /// Per-unit / per-process CPU counter (`unit_key -> usage_usec`) so exiting containers/tabs
    /// never cause aggregate counter drops.
    #[serde(default)]
    pub unit_usage: HashMap<String, u64>,
    /// Cumulative GPU engine busy time in nanoseconds (from `/proc/<pid>/fdinfo` `drm-engine-*`)
    #[serde(default)]
    pub gpu_ns: u64,
    /// Per-unit cumulative GPU engine time in nanoseconds (`unit_key -> gpu_ns`)
    #[serde(default)]
    pub unit_gpu_ns: HashMap<String, u64>,
    /// Cumulative block I/O bytes (read + write) from cgroup v2 `io.stat`
    #[serde(default)]
    pub io_bytes: u64,
    /// Per-unit cumulative block I/O bytes (`unit_key -> io_bytes`)
    #[serde(default)]
    pub unit_io_bytes: HashMap<String, u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChildProcessInfo {
    pub pid: u32,
    pub name: String,
    pub cmdline: String,
    pub cpu_secs: f64,
    pub memory_mb: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppDeltaUsage {
    pub app_name: String,
    pub category: String,
    pub unit_hint: String,
    /// Battery percentage points drained by this app during the interval
    pub battery_pct: f64,
    /// Battery percentage points drained while this app's window was focused in the foreground
    pub focused_battery_pct: f64,
    /// Energy consumed in Wh by this app during the interval
    pub energy_wh: f64,
    /// CPU time consumed in seconds during the interval
    pub cpu_secs: f64,
    /// Wall-clock active seconds during the interval (if app used >0.15% CPU)
    pub active_secs: f64,
    /// Wall-clock seconds this app's window was focused during the interval
    pub focused_secs: f64,
    /// Estimated instantaneous power draw in Watts
    pub live_power_w: f64,
    /// Instantaneous CPU load percentage (100% = 1 full core)
    pub live_cpu_pct: f64,
    /// Instantaneous GPU engine load percentage (100% = 1 full GPU engine)
    #[serde(default)]
    pub live_gpu_pct: f64,
    /// Instantaneous block I/O throughput in MB/s (read + write from cgroup `io.stat`)
    #[serde(default)]
    pub io_mb_per_s: f64,
    /// Current resident/cgroup memory in MB
    pub memory_mb: f64,
    /// Number of processes/threads in the app group
    pub pids_count: u32,
    /// Whether this app's cgroup or process group is currently frozen
    pub is_frozen: bool,
    /// Whether this app's window is currently focused
    pub is_focused: bool,
    /// Attribution confidence level (`MeasuredTotalModelledSplit`, `Modelled`, or `Estimated`)
    #[serde(default)]
    pub confidence: Confidence,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_counter(name: &str, usec: u64, focused: bool) -> RawAppCounter {
        let mut unit_usage = HashMap::new();
        unit_usage.insert(format!("{name}.service"), usec);
        RawAppCounter {
            app_name: name.to_string(),
            category: "App".to_string(),
            unit_hint: "app.service".to_string(),
            usage_usec: usec,
            user_usec: usec,
            system_usec: 0,
            memory_bytes: 100 * 1024 * 1024,
            pids_count: 2,
            is_frozen: false,
            is_focused: focused,
            unit_usage,
            gpu_ns: 0,
            unit_gpu_ns: HashMap::new(),
            io_bytes: 0,
            unit_io_bytes: HashMap::new(),
        }
    }

    #[test]
    fn suspend_gap_skips_app_attribution() {
        let mut init = HashMap::new();
        init.insert("Waterfox".to_string(), fake_counter("Waterfox", 1_000_000, false));
        let mut tracker = AppEnergyTracker {
            prev_counters: init,
            prev_monotonic_s: 100.0,
            prev_suspended_s: 0.0,
            prev_rapl_packages: Vec::new(),
            dri_fd_cache: DriFdCache::new(),
            max_dt_secs: 45.0,
        };

        let mut next = HashMap::new();
        next.insert("Waterfox".to_string(), fake_counter("Waterfox", 2_000_000, false));
        let (deltas, _) = tracker.compute_delta_from_snapshots(
            next,
            SampleInput {
                raw_dt_secs: 5.0,
                slept_delta_secs: 28_800.0,
                power_w: 18.0,
                energy_full_wh: 60.0,
                is_discharging: true,
                raw_display_w: 2.0,
                rapl_power_w: None,
                hwmon_power_w: None,
                cpu_w_per_core: 12.0,
                baseline_max_w: 1.0,
                rapl_idle_floor_w: 0.0,
            },
        );
        assert!(deltas.is_empty());
    }

    #[test]
    fn interval_30s_attributes_full_duration_while_capping_huge_pauses() {
        let mut init = HashMap::new();
        init.insert("Code".to_string(), fake_counter("Code", 1_000_000, true));
        let mut tracker = AppEnergyTracker {
            prev_counters: init,
            prev_monotonic_s: 100.0,
            prev_suspended_s: 0.0,
            prev_rapl_packages: Vec::new(),
            dri_fd_cache: DriFdCache::new(),
            max_dt_secs: 45.0,
        };

        let mut next = HashMap::new();
        next.insert("Code".to_string(), fake_counter("Code", 31_000_000, true));
        let (deltas, dt) = tracker.compute_delta_from_snapshots(
            next,
            SampleInput {
                raw_dt_secs: 30.0,
                slept_delta_secs: 0.0,
                power_w: 12.0,
                energy_full_wh: 60.0,
                is_discharging: true,
                raw_display_w: 2.0,
                rapl_power_w: None,
                hwmon_power_w: None,
                cpu_w_per_core: 12.0,
                baseline_max_w: 1.0,
                rapl_idle_floor_w: 0.0,
            },
        );
        assert!((dt - 30.0).abs() < 1e-6);
        let total_wh: f64 = deltas.iter().map(|d| d.energy_wh).sum();
        // 12W * (30s / 3600) = 0.10 Wh
        assert!((total_wh - 0.10).abs() < 1e-4);
    }

    #[test]
    fn exiting_sub_unit_does_not_inflate_remaining_unit_delta() {
        // Probe P1-1: Docker has 2 containers (c1 = 100s, c2 = 10s). c1 exits, c2 advances by 0.5s (to 10.5s).
        // Editor advances by 1.0s.
        let mut docker_prev = fake_counter("Docker / Containers", 110_000_000, false);
        docker_prev.unit_usage.clear();
        docker_prev.unit_usage.insert("c1".to_string(), 100_000_000);
        docker_prev.unit_usage.insert("c2".to_string(), 10_000_000);

        let mut docker_curr = fake_counter("Docker / Containers", 10_500_000, false);
        docker_curr.unit_usage.clear();
        docker_curr.unit_usage.insert("c2".to_string(), 10_500_000);

        let mut init = HashMap::new();
        init.insert("Docker / Containers".to_string(), docker_prev);
        init.insert("Code".to_string(), fake_counter("Code", 5_000_000, true));

        let mut tracker = AppEnergyTracker {
            prev_counters: init,
            prev_monotonic_s: 0.0,
            prev_suspended_s: 0.0,
            prev_rapl_packages: Vec::new(),
            dri_fd_cache: DriFdCache::new(),
            max_dt_secs: 45.0,
        };

        let mut next = HashMap::new();
        next.insert("Docker / Containers".to_string(), docker_curr);
        next.insert("Code".to_string(), fake_counter("Code", 6_000_000, true));

        let (deltas, _) = tracker.compute_delta_from_snapshots(
            next,
            SampleInput {
                raw_dt_secs: 5.0,
                slept_delta_secs: 0.0,
                power_w: 12.0,
                energy_full_wh: 60.0,
                is_discharging: true,
                raw_display_w: 2.0,
                rapl_power_w: None,
                hwmon_power_w: None,
                cpu_w_per_core: 12.0,
                baseline_max_w: 1.0,
                rapl_idle_floor_w: 0.0,
            },
        );
        let docker = deltas.iter().find(|d| d.app_name == "Docker / Containers").unwrap();
        let code = deltas.iter().find(|d| d.app_name == "Code").unwrap();
        assert!((docker.cpu_secs - 0.5).abs() < 1e-6);
        assert!((code.cpu_secs - 1.0).abs() < 1e-6);
        assert!(code.live_power_w > docker.live_power_w);
    }

    #[test]
    fn idle_machine_puts_power_in_unattributed_instead_of_tiny_process() {
        // Probe P1-2: one process at 0.04% CPU (2_000 usec over 5s), battery at 9W
        let mut init = HashMap::new();
        init.insert("TinyDaemon".to_string(), fake_counter("TinyDaemon", 100_000, false));
        let mut tracker = AppEnergyTracker {
            prev_counters: init,
            prev_monotonic_s: 10.0,
            prev_suspended_s: 0.0,
            prev_rapl_packages: Vec::new(),
            dri_fd_cache: DriFdCache::new(),
            max_dt_secs: 45.0,
        };
        let mut next = HashMap::new();
        next.insert("TinyDaemon".to_string(), fake_counter("TinyDaemon", 102_000, false));
        let (deltas, _) = tracker.compute_delta_from_snapshots(
            next,
            SampleInput {
                raw_dt_secs: 5.0,
                slept_delta_secs: 0.0,
                power_w: 9.0,
                energy_full_wh: 60.0,
                is_discharging: true,
                raw_display_w: 2.0,
                rapl_power_w: None,
                hwmon_power_w: None,
                cpu_w_per_core: 12.0,
                baseline_max_w: 1.0,
                rapl_idle_floor_w: 0.0,
            },
        );
        let daemon = deltas.iter().find(|d| d.app_name == "TinyDaemon").unwrap();
        let unattr = deltas
            .iter()
            .find(|d| d.app_name == "Unattributed / Hardware & Idle")
            .unwrap();
        assert!(daemon.live_power_w < 0.05);
        assert!(unattr.live_power_w > 6.5);
    }

    #[test]
    fn rapl_low_cpu_ramp_has_no_cliff_at_five_percent() {
        let eval = |cpu_ms: u64| -> f64 {
            let mut init = HashMap::new();
            init.insert("App".to_string(), fake_counter("App", 1_000_000, true));
            let mut tracker = AppEnergyTracker::from_initial(init, 45.0);
            let mut next = HashMap::new();
            next.insert(
                "App".to_string(),
                fake_counter("App", 1_000_000 + cpu_ms * 1_000, true),
            );
            let (deltas, _) = tracker.compute_delta_from_snapshots(
                next,
                SampleInput {
                    raw_dt_secs: 5.0,
                    slept_delta_secs: 0.0,
                    power_w: 12.0,
                    energy_full_wh: 60.0,
                    is_discharging: true,
                    raw_display_w: 2.0,
                    rapl_power_w: Some(4.0),
                    hwmon_power_w: None,
                    cpu_w_per_core: 2.0,
                    baseline_max_w: 1.0,
                    rapl_idle_floor_w: 0.0,
                },
            );
            deltas
                .iter()
                .find(|d| d.app_name == "App")
                .map(|d| d.live_power_w)
                .unwrap_or(0.0)
        };
        let w_49 = eval(245); // 4.9% of 1 core over 5s
        let w_51 = eval(255); // 5.1% of 1 core over 5s
        assert!(w_51 >= w_49);
        assert!(
            (w_51 - w_49) < 0.3,
            "unexpected discontinuity across 5% CPU: w_49={w_49}, w_51={w_51}"
        );
    }

    #[test]
    fn classification_strips_dbus_launcher_and_matches_tokens() {
        // Probe P1-6: D-Bus activated GNOME apps and Flatpak apps containing "apt" substring
        let (name1, cat1) =
            normalize_cgroup_unit("dbus-:1.2-org.gnome.Nautilus@0.service", "app").unwrap();
        assert_eq!(name1, "Nautilus");
        assert_eq!(cat1, "App");

        let (name2, cat2) =
            normalize_cgroup_unit("app-flatpak-net.sapples.LiveCaptions-1234.scope", "app")
                .unwrap();
        assert_eq!(name2, "LiveCaptions");
        assert_eq!(cat2, "App");

        let (name3, _) = normalize_cgroup_unit("dbus-broker.service", "system").unwrap();
        assert_eq!(name3, "D-Bus Message Broker");

        let (crd_name, crd_cat) =
            normalize_cgroup_unit("chrome-remote-desktop.service", "system").unwrap();
        assert_ne!(crd_name, "Google Chrome");
        assert_ne!(crd_cat, "Browser");

        let (mkc_name, mkc_cat) =
            normalize_cgroup_unit("mkchromecast.service", "app").unwrap();
        assert_ne!(mkc_name, "Google Chrome");
        assert_ne!(mkc_cat, "Browser");
    }

    #[test]
    fn user_app_rules_support_token_exact_substring_and_reject_invalid_toml() {
        let valid_toml = r#"
[[rules]]
pattern = "code"
name = "My Editor"
category = "Development"

[[rules]]
pattern = "coder"
name = "Coder Sub"
category = "App"
match = "substring"
"#;
        let rules = parse_user_app_rules_str(valid_toml).unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].match_mode, MatchMode::Token);
        assert_eq!(rules[1].match_mode, MatchMode::Substring);

        // `decoder` must NOT match `pattern = "code"` when match mode defaults to Token (`N-9`)
        let (dec_name, _) =
            normalize_cgroup_unit_with_rules("media-decoder.service", "app", &rules).unwrap();
        assert_ne!(dec_name, "My Editor");

        let (ed_name, _) =
            normalize_cgroup_unit_with_rules("app-code-123.scope", "app", &rules).unwrap();
        assert_eq!(ed_name, "My Editor");

        let (sub_name, _) =
            normalize_cgroup_unit_with_rules("my-opencoder.service", "app", &rules).unwrap();
        assert_eq!(sub_name, "Coder Sub");

        // Unknown key in `apps.toml` must return Err
        let invalid_toml = "[[rules]]\npatttern = 'code'\nname = 'X'\ncategory = 'App'\n";
        assert!(parse_user_app_rules_str(invalid_toml).is_err());
    }

    #[test]
    fn attributed_energy_never_exceeds_total_battery_energy() {
        for power_w in [2.5, 8.0, 15.0, 35.0] {
            for cpu_ms in [0u64, 50, 500, 5_000, 40_000] {
                let mut init = HashMap::new();
                init.insert("AppA".to_string(), fake_counter("AppA", 1_000_000, true));
                init.insert("AppB".to_string(), fake_counter("AppB", 1_000_000, false));
                let mut tracker = AppEnergyTracker {
                    prev_counters: init,
                    prev_monotonic_s: 0.0,
                    prev_suspended_s: 0.0,
                    prev_rapl_packages: Vec::new(),
                    dri_fd_cache: DriFdCache::new(),
                    max_dt_secs: 45.0,
                };
                let mut next = HashMap::new();
                next.insert(
                    "AppA".to_string(),
                    fake_counter("AppA", 1_000_000 + cpu_ms * 1_000, true),
                );
                next.insert(
                    "AppB".to_string(),
                    fake_counter("AppB", 1_000_000 + (cpu_ms / 2) * 1_000, false),
                );
                let (deltas, dt) = tracker.compute_delta_from_snapshots(
                    next,
                    SampleInput {
                        raw_dt_secs: 5.0,
                        slept_delta_secs: 0.0,
                        power_w,
                        energy_full_wh: 60.0,
                        is_discharging: true,
                        raw_display_w: 2.5,
                        rapl_power_w: None,
                        hwmon_power_w: None,
                        cpu_w_per_core: 12.0,
                        baseline_max_w: 1.0,
                        rapl_idle_floor_w: 0.0,
                    },
                );
                let sum_wh: f64 = deltas.iter().map(|d| d.energy_wh).sum();
                let budget_wh = power_w * (dt / 3600.0);
                assert!(
                    sum_wh <= budget_wh + 1e-6,
                    "attributed {sum_wh} Wh exceeded budget {budget_wh} Wh at power={power_w}W"
                );
            }
        }
    }

    #[test]
    fn parses_cgroup_io_stat_and_drm_fdinfo() {
        let io_raw = "\
259:0 rbytes=1000 wbytes=2500 rios=10 wios=20 dbytes=0 dios=0
251:0 rbytes=500 wbytes=0 rios=1 wios=0
";
        assert_eq!(parse_cgroup_io_stat(io_raw), 4000);

        let fdinfo = "\
pos:\t0
drm-driver:\tamdgpu
drm-client-id:\t21
drm-engine-gfx:\t671653463948 ns
drm-engine-compute:\t1039798530 ns
";
        let (key, ns) = parse_drm_fdinfo(fdinfo).unwrap();
        assert_eq!(key, "amdgpu:21");
        assert_eq!(ns, 671_653_463_948 + 1_039_798_530);
        assert!(parse_drm_fdinfo("pos:\t0\nflags:\t02000002\n").is_none());
    }

    #[test]
    fn hwmon_ppt_power_upgrades_confidence_and_attributes_gpu_workloads() {
        let mut init = HashMap::new();
        let mut vid_prev = fake_counter("mpv Video Player", 1_000_000, true);
        vid_prev.gpu_ns = 1_000_000_000;
        vid_prev
            .unit_gpu_ns
            .insert("mpv.service".to_string(), 1_000_000_000);
        init.insert("mpv Video Player".to_string(), vid_prev);
        init.insert("IdleApp".to_string(), fake_counter("IdleApp", 1_000_000, false));

        let mut tracker = AppEnergyTracker::from_initial(init, 45.0);

        let mut next = HashMap::new();
        // mpv uses low CPU (0.1s over 5s = 2% CPU) but heavy GPU (2.5s engine time = 50% GPU)
        let mut vid_next = fake_counter("mpv Video Player", 1_100_000, true);
        vid_next.gpu_ns = 3_500_000_000;
        vid_next
            .unit_gpu_ns
            .insert("mpv.service".to_string(), 3_500_000_000);
        next.insert("mpv Video Player".to_string(), vid_next);
        // IdleApp uses slightly more CPU (0.2s) but 0 GPU
        next.insert("IdleApp".to_string(), fake_counter("IdleApp", 1_200_000, false));

        let (deltas, _) = tracker.compute_delta_from_snapshots(
            next,
            SampleInput {
                raw_dt_secs: 5.0,
                slept_delta_secs: 0.0,
                power_w: 14.0,
                energy_full_wh: 60.0,
                is_discharging: true,
                raw_display_w: 2.0,
                rapl_power_w: None,
                hwmon_power_w: Some(8.0), // Unprivileged amdgpu PPT!
                cpu_w_per_core: 1.35,
                baseline_max_w: 2.0,
                rapl_idle_floor_w: 0.0,
            },
        );
        let mpv = deltas.iter().find(|d| d.app_name == "mpv Video Player").unwrap();
        let idle = deltas.iter().find(|d| d.app_name == "IdleApp").unwrap();
        assert_eq!(mpv.confidence, Confidence::MeasuredTotalModelledSplit);
        assert!((mpv.live_gpu_pct - 50.0).abs() < 0.1);
        assert!(
            mpv.live_power_w > idle.live_power_w * 5.0,
            "GPU video player should absorb most PPT power: mpv={}W idle={}W",
            mpv.live_power_w,
            idle.live_power_w
        );
    }

    #[test]
    fn rustybattery_service_normalizes_cleanly() {
        let (name, cat) = normalize_cgroup_unit("rustybattery.service", "app").unwrap();
        assert_eq!(name, "RustyBattery");
        assert_eq!(cat, "Background");
    }

    #[test]
    fn gnome_dbus_session_helpers_classify_as_system_or_desktop_ui() {
        let system_units = [
            "gcr-ssh-agent.service",
            "dbus-:1.2-org.freedesktop.secrets@0.service",
            "dbus-:1.2-org.gnome.Identity@0.service",
            "dbus-:1.2-org.gnome.OnlineAccounts@0.service",
        ];
        for unit in system_units {
            let (_, cat) = normalize_cgroup_unit_with_rules(unit, "app", &[]).unwrap();
            assert_eq!(cat, "System", "expected System for {unit}");
        }

        let desktop_units = [
            "dconf.service",
            "dbus-:1.19-org.a11y.atspi.Registry@0.service",
            "dbus-:1.2-org.gnome.ScreenSaver@0.service",
            "dbus-:1.2-org.gnome.Shell.Notifications@0.service",
        ];
        for unit in desktop_units {
            let (_, cat) = normalize_cgroup_unit_with_rules(unit, "app", &[]).unwrap();
            assert_eq!(cat, "Desktop UI", "expected Desktop UI for {unit}");
        }
    }

    #[test]
    fn display_managers_classify_as_system() {
        let units = [
            "gdm.service",
            "gdm-session-worker",
            "gdm-wayland-session",
            "gdm-x-session",
            "sddm.service",
            "lightdm.service",
            "greetd.service",
        ];
        for unit in units {
            let (name, cat) = normalize_cgroup_unit_with_rules(unit, "system", &[]).unwrap();
            assert_eq!(name, "Display Manager", "unexpected name for {unit}");
            assert_eq!(cat, "System", "unexpected category for {unit}");
        }
    }

    #[test]
    fn dri_fd_cache_hits_expires_rescans_on_enoent_and_prunes() {
        use std::os::unix::fs::symlink;
        use std::time::{Duration, Instant};

        let uniq = format!(
            "rb_dricache_{}_{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        );
        let proc_root = std::env::temp_dir().join(uniq);
        let fd_dir = proc_root.join("4242/fd");
        let fdinfo_dir = proc_root.join("4242/fdinfo");
        std::fs::create_dir_all(&fd_dir).unwrap();
        std::fs::create_dir_all(&fdinfo_dir).unwrap();

        symlink("/dev/dri/renderD128", fd_dir.join("7")).unwrap();
        symlink("/dev/null", fd_dir.join("3")).unwrap();
        std::fs::write(
            fdinfo_dir.join("7"),
            "drm-driver:\tamdgpu\ndrm-client-id:\t9\ndrm-engine-gfx:\t5000000 ns\n",
        )
        .unwrap();

        let mut cache = DriFdCache::new();
        let t0 = Instant::now();
        let mut seen = HashSet::new();

        // First call: cold miss -> scans fd dir and caches [7]
        let ns1 = attribution::read_pid_gpu_ns_in(&proc_root, 4242, t0, &mut cache, &mut seen);
        assert_eq!(ns1, 5_000_000);
        assert_eq!(cache.get_cached(4242, t0), Some(&[7u32][..]));

        // Remove fd/7 symlink while keeping fdinfo/7 updated -> cache hit (< 30s) must NOT rescan fd/
        std::fs::remove_file(fd_dir.join("7")).unwrap();
        std::fs::write(
            fdinfo_dir.join("7"),
            "drm-driver:\tamdgpu\ndrm-client-id:\t9\ndrm-engine-gfx:\t9000000 ns\n",
        )
        .unwrap();
        seen.clear();
        let t1 = t0 + Duration::from_secs(10);
        let ns2 = attribution::read_pid_gpu_ns_in(&proc_root, 4242, t1, &mut cache, &mut seen);
        assert_eq!(ns2, 9_000_000);

        // Remove fdinfo/7 and add new fd/12 -> ENOENT triggers rescan and updates cache to [12]
        std::fs::remove_file(fdinfo_dir.join("7")).unwrap();
        symlink("/dev/dri/renderD128", fd_dir.join("12")).unwrap();
        std::fs::write(
            fdinfo_dir.join("12"),
            "drm-driver:\tamdgpu\ndrm-client-id:\t10\ndrm-engine-gfx:\t12000000 ns\n",
        )
        .unwrap();
        seen.clear();
        let ns3 = attribution::read_pid_gpu_ns_in(&proc_root, 4242, t1, &mut cache, &mut seen);
        assert_eq!(ns3, 12_000_000);
        assert_eq!(cache.get_cached(4242, t1), Some(&[12u32][..]));

        // Expiry after >= 30s TTL
        let t_expired = t1 + Duration::from_secs(31);
        assert!(cache.get_cached(4242, t_expired).is_none());

        // Pruning drops dead and expired PIDs
        cache.insert(9999, t_expired, Vec::new());
        let mut active = HashSet::new();
        active.insert(9999);
        cache.prune(&active, t_expired);
        assert_eq!(cache.len(), 1);
        assert!(cache.get_cached(9999, t_expired).is_some());
        assert!(cache.get_cached(4242, t_expired).is_none());

        let _ = std::fs::remove_dir_all(&proc_root);
    }

    #[test]
    fn soc_idle_floor_splits_measured_idle_and_preserves_energy_conservation() {
        let mut init = HashMap::new();
        init.insert("Compiler".to_string(), fake_counter("Compiler", 1_000_000, true));
        let mut tracker = AppEnergyTracker::from_initial(init, 45.0);

        let mut next = HashMap::new();
        next.insert("Compiler".to_string(), fake_counter("Compiler", 3_500_000, true));
        let (deltas, dt) = tracker.compute_delta_from_snapshots(
            next,
            SampleInput {
                raw_dt_secs: 5.0,
                slept_delta_secs: 0.0,
                power_w: 14.0,
                energy_full_wh: 60.0,
                is_discharging: true,
                raw_display_w: 2.0,
                rapl_power_w: None,
                hwmon_power_w: Some(7.5),
                cpu_w_per_core: 8.0,
                baseline_max_w: 1.5,
                rapl_idle_floor_w: 2.5,
            },
        );

        let soc = deltas
            .iter()
            .find(|d| d.app_name == "SoC & Hardware Idle (measured)")
            .expect("expected measured SoC idle floor row");
        let unattr = deltas
            .iter()
            .find(|d| d.app_name == "Unattributed / Hardware & Idle")
            .expect("expected residual unattributed row");

        assert_eq!(soc.category, "System");
        assert_eq!(soc.confidence, Confidence::MeasuredTotalModelledSplit);
        assert!((soc.live_power_w - 2.5).abs() < 1e-6);
        assert_eq!(unattr.confidence, Confidence::Estimated);
        // 14.0W total - 2.0W display - 5.0W compiler - 2.5W SoC floor = 4.5W residual
        assert!((unattr.live_power_w - 4.5).abs() < 1e-6);

        let sum_wh: f64 = deltas.iter().map(|d| d.energy_wh).sum();
        let battery_wh = 14.0 * (dt / 3600.0);
        assert!(
            (sum_wh - battery_wh).abs() < 1e-6 && sum_wh <= battery_wh + 1e-9,
            "energy conservation violated: sum={sum_wh} battery={battery_wh}"
        );
    }

    #[test]
    fn ac_mode_reports_live_watts_with_zero_battery_drain() {
        let mut init = HashMap::new();
        init.insert("Compiler".to_string(), fake_counter("Compiler", 1_000_000, true));
        let mut tracker = AppEnergyTracker::from_initial(init, 45.0);

        // 1. AC with hardware telemetry (hwmon PPT)
        let mut next1 = HashMap::new();
        next1.insert("Compiler".to_string(), fake_counter("Compiler", 3_500_000, true));
        let (deltas_hw, _) = tracker.compute_delta_from_snapshots(
            next1,
            SampleInput {
                raw_dt_secs: 5.0,
                slept_delta_secs: 0.0,
                power_w: 0.0,
                energy_full_wh: 60.0,
                is_discharging: false,
                raw_display_w: 2.0,
                rapl_power_w: None,
                hwmon_power_w: Some(12.0),
                cpu_w_per_core: 8.0,
                baseline_max_w: 1.5,
                rapl_idle_floor_w: 2.0,
            },
        );
        let comp_hw = deltas_hw.iter().find(|d| d.app_name == "Compiler").unwrap();
        assert_eq!(comp_hw.energy_wh, 0.0);
        assert_eq!(comp_hw.battery_pct, 0.0);
        assert!((comp_hw.live_power_w - 10.0).abs() < 1e-6);
        assert_eq!(comp_hw.confidence, Confidence::MeasuredTotalModelledSplit);

        // 2. AC without hardware telemetry (falls back to CPU model)
        let mut next2 = HashMap::new();
        next2.insert("Compiler".to_string(), fake_counter("Compiler", 6_000_000, true));
        let (deltas_mod, _) = tracker.compute_delta_from_snapshots(
            next2,
            SampleInput {
                raw_dt_secs: 5.0,
                slept_delta_secs: 0.0,
                power_w: 0.0,
                energy_full_wh: 60.0,
                is_discharging: false,
                raw_display_w: 2.0,
                rapl_power_w: None,
                hwmon_power_w: None,
                cpu_w_per_core: 8.0,
                baseline_max_w: 1.5,
                rapl_idle_floor_w: 2.0,
            },
        );
        let comp_mod = deltas_mod.iter().find(|d| d.app_name == "Compiler").unwrap();
        assert_eq!(comp_mod.energy_wh, 0.0);
        assert_eq!(comp_mod.battery_pct, 0.0);
        // 2.5s / 5.0s = 0.5 core * 8.0 W/core = 4.0 W
        assert!((comp_mod.live_power_w - 4.0).abs() < 1e-6);
        assert_eq!(comp_mod.confidence, Confidence::Modelled);
    }
}
