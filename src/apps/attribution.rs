use super::classify::{
    load_user_app_rules, normalize_cgroup_unit_with_rules, resolve_proc_app_name, UserAppRule,
};
use super::focus::detect_focused_apps;
use super::{AppDeltaUsage, ChildProcessInfo, Confidence, Focus, RawAppCounter};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const DRI_FD_CACHE_TTL: Duration = Duration::from_secs(30);

/// Per-PID cache of `/dev/dri/*` file descriptor numbers (30s TTL) to eliminate thousands
/// of `/proc/<pid>/fd/*` `readlink` calls on every daemon tick.
#[derive(Debug, Default)]
pub struct DriFdCache {
    entries: HashMap<u32, (Instant, Vec<u32>)>,
}

impl DriFdCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_cached(&self, pid: u32, now: Instant) -> Option<&[u32]> {
        let (ts, fds) = self.entries.get(&pid)?;
        (now.saturating_duration_since(*ts) < DRI_FD_CACHE_TTL).then_some(fds.as_slice())
    }

    pub fn insert(&mut self, pid: u32, now: Instant, fds: Vec<u32>) {
        self.entries.insert(pid, (now, fds));
    }

    pub fn invalidate(&mut self, pid: u32) {
        self.entries.remove(&pid);
    }

    pub fn prune(&mut self, active_pids: &HashSet<u32>, now: Instant) {
        self.entries.retain(|pid, (ts, _)| {
            active_pids.contains(pid) && now.saturating_duration_since(*ts) < DRI_FD_CACHE_TTL
        });
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

fn read_cgroup_cpu_stat(dir: &Path) -> Option<(u64, u64, u64)> {
    let content = fs::read_to_string(dir.join("cpu.stat")).ok()?;
    let mut usage = 0u64;
    let mut user = 0u64;
    let mut sys = 0u64;
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let Some(k) = parts.next() else { continue };
        let Some(v) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        match k {
            "usage_usec" => usage = v,
            "user_usec" => user = v,
            "system_usec" => sys = v,
            _ => {}
        }
    }
    if usage == 0 && (user > 0 || sys > 0) {
        usage = user + sys;
    }
    if usage > 0 {
        Some((usage, user, sys))
    } else {
        None
    }
}

pub(super) fn read_cgroup_u64(dir: &Path, filename: &str) -> u64 {
    fs::read_to_string(dir.join(filename))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

/// Parses cgroup v2 `io.stat` lines (`259:0 rbytes=... wbytes=...`) and returns total `rbytes + wbytes`.
pub fn parse_cgroup_io_stat(content: &str) -> u64 {
    let mut total = 0u64;
    for line in content.lines() {
        for tok in line.split_whitespace().skip(1) {
            if let Some(val) = tok
                .strip_prefix("rbytes=")
                .or_else(|| tok.strip_prefix("wbytes="))
            {
                if let Ok(b) = val.parse::<u64>() {
                    total = total.saturating_add(b);
                }
            }
        }
    }
    total
}

fn read_cgroup_io_bytes(dir: &Path) -> u64 {
    fs::read_to_string(dir.join("io.stat"))
        .map(|s| parse_cgroup_io_stat(&s))
        .unwrap_or(0)
}

/// Parses a single `/proc/<pid>/fdinfo/<fd>` DRM block and returns `(client_key, total_engine_ns)`
/// so duplicated fds sharing the same `drm-driver` + `drm-client-id` are deduplicated cleanly.
pub fn parse_drm_fdinfo(content: &str) -> Option<(String, u64)> {
    let mut driver: Option<&str> = None;
    let mut client_id: Option<&str> = None;
    let mut engine_ns = 0u64;

    for line in content.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if key == "drm-driver" {
            driver = Some(val);
        } else if key == "drm-client-id" {
            client_id = Some(val);
        } else if key.starts_with("drm-engine-") {
            if let Some(num_str) = val.split_whitespace().next() {
                if let Ok(ns) = num_str.parse::<u64>() {
                    engine_ns = engine_ns.saturating_add(ns);
                }
            }
        }
    }

    if engine_ns == 0 {
        return None;
    }
    let key = format!(
        "{}:{}",
        driver.unwrap_or("drm"),
        client_id.unwrap_or("0")
    );
    Some((key, engine_ns))
}

pub(super) fn read_pid_gpu_ns_in(
    proc_root: &Path,
    pid: u32,
    now: Instant,
    dri_cache: &mut DriFdCache,
    seen_clients: &mut HashSet<String>,
) -> u64 {
    let mut total_ns = 0u64;

    if let Some(cached_fds) = dri_cache.get_cached(pid, now) {
        if cached_fds.is_empty() {
            return 0;
        }
        let mut needs_rescan = false;
        for &fd in cached_fds {
            let fdinfo_path = proc_root.join(format!("{pid}/fdinfo/{fd}"));
            match fs::read_to_string(&fdinfo_path) {
                Ok(content) => {
                    if let Some((client_key, ns)) = parse_drm_fdinfo(&content) {
                        if seen_clients.insert(client_key) {
                            total_ns = total_ns.saturating_add(ns);
                        }
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    needs_rescan = true;
                    break;
                }
                Err(_) => {}
            }
        }
        if !needs_rescan {
            return total_ns;
        }
    }

    let fd_dir = proc_root.join(format!("{pid}/fd"));
    let entries = match fs::read_dir(&fd_dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            dri_cache.invalidate(pid);
            return total_ns;
        }
        Err(_) => {
            dri_cache.insert(pid, now, Vec::new());
            return total_ns;
        }
    };

    let mut dri_fds = Vec::new();
    for entry in entries.flatten() {
        let Ok(target) = fs::read_link(entry.path()) else {
            continue;
        };
        if !target.to_string_lossy().starts_with("/dev/dri/") {
            continue;
        }
        let Some(fd_num) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        dri_fds.push(fd_num);
        let fdinfo_path = proc_root.join(format!("{pid}/fdinfo/{fd_num}"));
        if let Ok(content) = fs::read_to_string(fdinfo_path) {
            if let Some((client_key, ns)) = parse_drm_fdinfo(&content) {
                if seen_clients.insert(client_key) {
                    total_ns = total_ns.saturating_add(ns);
                }
            }
        }
    }

    dri_cache.insert(pid, now, dri_fds);
    total_ns
}

fn read_cgroup_gpu_ns(
    dir: &Path,
    seen_clients: &mut HashSet<String>,
    seen_pids: &mut HashSet<u32>,
    dri_cache: &mut DriFdCache,
    now: Instant,
) -> u64 {
    let Ok(procs) = fs::read_to_string(dir.join("cgroup.procs")) else {
        return 0;
    };
    let proc_root = Path::new("/proc");
    let mut total_ns = 0u64;
    for line in procs.lines().take(64) {
        let Ok(pid) = line.trim().parse::<u32>() else {
            continue;
        };
        seen_pids.insert(pid);
        total_ns = total_ns.saturating_add(read_pid_gpu_ns_in(
            proc_root,
            pid,
            now,
            dri_cache,
            seen_clients,
        ));
    }
    total_ns
}

/// Lists the top child processes inside an application's cgroups (or matching `/proc` PIDs),
/// sorted by cumulative CPU time then resident memory descending — useful for drilling into
/// terminals (`Ghostty`, `Kitty`), browsers, or container groups (`v0.15.0`).
pub fn read_app_child_processes(app_name: &str, limit: usize) -> Vec<ChildProcessInfo> {
    let clk_tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as f64;

    let mut pids: HashSet<u32> = HashSet::new();
    for dir in crate::optimize::find_app_cgroup_dirs(app_name) {
        if let Ok(procs) = fs::read_to_string(dir.join("cgroup.procs")) {
            for line in procs.lines() {
                if let Ok(p) = line.trim().parse::<u32>() {
                    pids.insert(p);
                }
            }
        }
    }

    let mut out = Vec::new();
    for pid in pids {
        let pid_dir = PathBuf::from(format!("/proc/{pid}"));
        let Ok(stat_str) = fs::read_to_string(pid_dir.join("stat")) else {
            continue;
        };
        let Some(open_paren) = stat_str.find('(') else { continue };
        let Some(close_paren) = stat_str.rfind(')') else { continue };
        let comm = stat_str[open_paren + 1..close_paren].to_string();
        let after: Vec<&str> = stat_str[close_paren + 2..].split_whitespace().collect();
        if after.len() < 22 {
            continue;
        }
        let utime = after[11].parse::<u64>().unwrap_or(0) as f64;
        let stime = after[12].parse::<u64>().unwrap_or(0) as f64;
        let rss_pages = after[21].parse::<u64>().unwrap_or(0) as f64;
        let cpu_secs = (utime + stime) / clk_tck;
        let memory_mb = (rss_pages * page_size) / (1024.0 * 1024.0);

        let cmdline_raw = fs::read_to_string(pid_dir.join("cmdline"))
            .unwrap_or_default()
            .replace('\0', " ");
        let cmdline = cmdline_raw.trim().to_string();
        let display_cmd = if cmdline.is_empty() {
            comm.clone()
        } else {
            cmdline
                .split_whitespace()
                .take(4)
                .collect::<Vec<_>>()
                .join(" ")
        };

        out.push(ChildProcessInfo {
            pid,
            name: comm,
            cmdline: display_cmd,
            cpu_secs,
            memory_mb,
        });
    }

    out.sort_by(|a, b| {
        b.cpu_secs
            .partial_cmp(&a.cpu_secs)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                b.memory_mb
                    .partial_cmp(&a.memory_mb)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });
    out.truncate(limit.max(1));
    out
}

struct ScanCtx<'a> {
    map: &'a mut HashMap<String, RawAppCounter>,
    focused_set: &'a Focus,
    user_rules: &'a [UserAppRule],
    seen_drm_clients: &'a mut HashSet<String>,
    seen_pids: &'a mut HashSet<u32>,
    dri_cache: &'a mut DriFdCache,
    now: Instant,
}

fn scan_slice_dir(slice_dir: &Path, slice_type: &str, ctx: &mut ScanCtx<'_>) {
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
            scan_slice_dir(&path, slice_type, ctx);
            continue;
        }
        if unit_name.starts_with("session-") && unit_name.ends_with(".scope") {
            continue;
        }

        let Some((app_name, category)) =
            normalize_cgroup_unit_with_rules(&unit_name, slice_type, ctx.user_rules)
        else {
            continue;
        };
        let Some((usage_usec, user_usec, system_usec)) = read_cgroup_cpu_stat(&path) else {
            continue;
        };
        let memory_bytes = read_cgroup_u64(&path, "memory.current");
        let pids_count = read_cgroup_u64(&path, "pids.current") as u32;
        let frozen = read_cgroup_u64(&path, "cgroup.freeze") == 1 && pids_count > 0;
        let io_bytes = read_cgroup_io_bytes(&path);
        let gpu_ns = if slice_type != "system" && pids_count > 0 && !frozen {
            read_cgroup_gpu_ns(
                &path,
                ctx.seen_drm_clients,
                ctx.seen_pids,
                ctx.dri_cache,
                ctx.now,
            )
        } else {
            0
        };
        let is_focused = ctx.focused_set.contains(&app_name);
        let unit_key = path.to_string_lossy().to_string();

        let entry_counter = ctx
            .map
            .entry(app_name.clone())
            .or_insert_with(|| RawAppCounter {
                app_name,
                category,
                unit_hint: unit_name.clone(),
                usage_usec: 0,
                user_usec: 0,
                system_usec: 0,
                memory_bytes: 0,
                pids_count: 0,
                is_frozen: false,
                is_focused: false,
                unit_usage: HashMap::new(),
                gpu_ns: 0,
                unit_gpu_ns: HashMap::new(),
                io_bytes: 0,
                unit_io_bytes: HashMap::new(),
            });
        entry_counter.usage_usec = entry_counter.usage_usec.saturating_add(usage_usec);
        entry_counter.user_usec = entry_counter.user_usec.saturating_add(user_usec);
        entry_counter.system_usec = entry_counter.system_usec.saturating_add(system_usec);
        entry_counter.memory_bytes = entry_counter.memory_bytes.saturating_add(memory_bytes);
        entry_counter.pids_count = entry_counter.pids_count.saturating_add(pids_count);
        entry_counter.gpu_ns = entry_counter.gpu_ns.saturating_add(gpu_ns);
        entry_counter.io_bytes = entry_counter.io_bytes.saturating_add(io_bytes);
        entry_counter.unit_usage.insert(unit_key.clone(), usage_usec);
        if gpu_ns > 0 {
            entry_counter.unit_gpu_ns.insert(unit_key.clone(), gpu_ns);
        }
        if io_bytes > 0 {
            entry_counter.unit_io_bytes.insert(unit_key, io_bytes);
        }
        if frozen {
            entry_counter.is_frozen = true;
        }
        if is_focused {
            entry_counter.is_focused = true;
        }
    }
}

/// Reads cumulative CPU microseconds, GPU engine time (using `dri_cache`), block I/O, memory,
/// PID counts, and focus state.
pub fn read_all_app_counters_with_cache(
    dri_cache: &mut DriFdCache,
) -> HashMap<String, RawAppCounter> {
    let mut map = HashMap::new();
    let focused_set = detect_focused_apps();
    let user_rules = load_user_app_rules();
    let mut seen_drm_clients = HashSet::new();
    let mut seen_pids = HashSet::new();
    let now = Instant::now();

    let uid = unsafe { libc::getuid() };
    let user_slice_dir = format!("/sys/fs/cgroup/user.slice/user-{uid}.slice");
    let user_service_dir = format!("{user_slice_dir}/user@{uid}.service");
    let user_base = Path::new(&user_service_dir);

    let mut had_user_app_slice = false;
    {
        let mut ctx = ScanCtx {
            map: &mut map,
            focused_set: &focused_set,
            user_rules: &user_rules,
            seen_drm_clients: &mut seen_drm_clients,
            seen_pids: &mut seen_pids,
            dri_cache,
            now,
        };
        if user_base.exists() {
            let app_slice = user_base.join("app.slice");
            if app_slice.exists() {
                scan_slice_dir(&app_slice, "app", &mut ctx);
                had_user_app_slice = !ctx.map.is_empty();
            }
            scan_slice_dir(&user_base.join("session.slice"), "session", &mut ctx);
            scan_slice_dir(&user_base.join("background.slice"), "background", &mut ctx);
        }

        let system_slice = Path::new("/sys/fs/cgroup/system.slice");
        if system_slice.exists() {
            scan_slice_dir(system_slice, "system", &mut ctx);
        }
    }

    dri_cache.prune(&seen_pids, now);

    if !had_user_app_slice || map.is_empty() {
        scan_proc_processes(&mut map, &focused_set);
    } else {
        // Also attribute TTY/SSH/WM-launched workloads in `user-<uid>.slice/session-*.scope`
        // that live outside `user@<uid>.service/{app,session,background}.slice`.
        scan_user_session_scopes(Path::new(&user_slice_dir), &mut map, &focused_set);
    }

    map
}

/// Reads cumulative CPU microseconds, GPU engine time, block I/O, memory, PID counts, and focus state.
pub fn read_all_app_counters() -> HashMap<String, RawAppCounter> {
    let mut cache = DriFdCache::new();
    read_all_app_counters_with_cache(&mut cache)
}

fn record_proc_pid_into_map(
    pid: u32,
    pid_dir: &Path,
    usec_per_tick: u64,
    page_size: u64,
    map: &mut HashMap<String, RawAppCounter>,
    focused_set: &Focus,
) {
    let Ok(stat_str) = fs::read_to_string(pid_dir.join("stat")) else {
        return;
    };
    let Some(open_paren) = stat_str.find('(') else {
        return;
    };
    let Some(close_paren) = stat_str.rfind(')') else {
        return;
    };
    let comm = &stat_str[open_paren + 1..close_paren];
    let after: Vec<&str> = stat_str[close_paren + 2..].split_whitespace().collect();
    if after.len() < 22 {
        return;
    }
    let state_char = after[0];
    let utime = after[11].parse::<u64>().unwrap_or(0) * usec_per_tick;
    let stime = after[12].parse::<u64>().unwrap_or(0) * usec_per_tick;
    let starttime = after[19].parse::<u64>().unwrap_or(0);
    let rss_pages = after[21].parse::<u64>().unwrap_or(0);
    let usage = utime + stime;
    if usage == 0 {
        return;
    }
    let (app_name, category) = resolve_proc_app_name(pid_dir, comm);
    let is_focused = focused_set.contains(&app_name);
    let unit_key = format!("proc:{pid}:{starttime}");
    let counter = map.entry(app_name.clone()).or_insert_with(|| RawAppCounter {
        app_name,
        category,
        unit_hint: format!("proc:{comm}"),
        usage_usec: 0,
        user_usec: 0,
        system_usec: 0,
        memory_bytes: 0,
        pids_count: 0,
        is_frozen: false,
        is_focused: false,
        unit_usage: HashMap::new(),
        gpu_ns: 0,
        unit_gpu_ns: HashMap::new(),
        io_bytes: 0,
        unit_io_bytes: HashMap::new(),
    });
    counter.usage_usec = counter.usage_usec.saturating_add(usage);
    counter.user_usec = counter.user_usec.saturating_add(utime);
    counter.system_usec = counter.system_usec.saturating_add(stime);
    counter.memory_bytes = counter
        .memory_bytes
        .saturating_add(rss_pages.saturating_mul(page_size));
    counter.pids_count = counter.pids_count.saturating_add(1);
    counter.unit_usage.insert(unit_key, usage);
    if state_char == "T" {
        counter.is_frozen = true;
    }
    if is_focused {
        counter.is_focused = true;
    }
}

/// Scans `user-<uid>.slice/session-*.scope/cgroup.procs` for TTY, SSH, and WM-launched user
/// workloads that run outside `user@<uid>.service/app.slice` without scanning all of `/proc`.
fn scan_user_session_scopes(
    user_slice_dir: &Path,
    map: &mut HashMap<String, RawAppCounter>,
    focused_set: &Focus,
) {
    let Ok(entries) = fs::read_dir(user_slice_dir) else {
        return;
    };
    let clk_tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
    let usec_per_tick = 1_000_000 / clk_tck;

    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("session-") || !name.ends_with(".scope") {
            continue;
        }
        let Ok(procs) = fs::read_to_string(entry.path().join("cgroup.procs")) else {
            continue;
        };
        for line in procs.lines().take(256) {
            let Ok(pid) = line.trim().parse::<u32>() else {
                continue;
            };
            let pid_dir = PathBuf::from(format!("/proc/{pid}"));
            record_proc_pid_into_map(pid, &pid_dir, usec_per_tick, page_size, map, focused_set);
        }
    }
}

fn scan_proc_processes(map: &mut HashMap<String, RawAppCounter>, focused_set: &Focus) {
    let Ok(entries) = fs::read_dir("/proc") else {
        return;
    };
    let clk_tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
    let usec_per_tick = 1_000_000 / clk_tck;

    for entry in entries.flatten() {
        let name = entry.file_name();
        let pid_str = name.to_string_lossy();
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };

        let pid_dir = entry.path();
        if let Ok(cg) = fs::read_to_string(pid_dir.join("cgroup")) {
            if cg.contains("/app.slice/")
                || cg.contains("/session.slice/")
                || cg.contains("/background.slice/")
                || cg.contains("/system.slice/")
            {
                continue;
            }
        }
        record_proc_pid_into_map(pid, &pid_dir, usec_per_tick, page_size, map, focused_set);
    }
}

/// Default maximum seconds a single awake tick can attribute (`max(15, 3 * interval)`).
const DEFAULT_MAX_SAMPLE_DT_SECS: f64 = 45.0;

#[derive(Debug, Clone)]
pub struct SampleInput {
    pub raw_dt_secs: f64,
    pub slept_delta_secs: f64,
    pub power_w: f64,
    pub energy_full_wh: f64,
    pub is_discharging: bool,
    pub raw_display_w: f64,
    pub rapl_power_w: Option<f64>,
    pub hwmon_power_w: Option<f64>,
    pub cpu_w_per_core: f64,
    pub baseline_max_w: f64,
    pub rapl_idle_floor_w: f64,
}

/// Stateful tracker that computes per-tick deltas between snapshots and attributes battery drain.
pub struct AppEnergyTracker {
    pub(super) prev_counters: HashMap<String, RawAppCounter>,
    pub(super) prev_monotonic_s: f64,
    pub(super) prev_suspended_s: f64,
    pub(super) prev_rapl_packages: Vec<crate::battery::RaplPackageSample>,
    pub(super) dri_fd_cache: DriFdCache,
    pub max_dt_secs: f64,
}

impl Default for AppEnergyTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl AppEnergyTracker {
    pub fn new() -> Self {
        let mut dri_fd_cache = DriFdCache::new();
        let initial = read_all_app_counters_with_cache(&mut dri_fd_cache);
        Self {
            prev_counters: initial,
            prev_monotonic_s: crate::battery::monotonic_secs(),
            prev_suspended_s: crate::battery::suspended_total_secs(),
            prev_rapl_packages: crate::battery::read_rapl_packages(),
            dri_fd_cache,
            max_dt_secs: DEFAULT_MAX_SAMPLE_DT_SECS,
        }
    }

    pub fn with_interval(interval_secs: u64) -> Self {
        let mut t = Self::new();
        t.max_dt_secs = (interval_secs.saturating_mul(4).max(30)) as f64;
        t
    }

    /// Constructs a tracker directly from an initial counter snapshot (used by offline trace replay
    /// and deterministic unit/integration tests without reading host `/sys/fs/cgroup`).
    pub fn from_initial(prev_counters: HashMap<String, RawAppCounter>, max_dt_secs: f64) -> Self {
        Self {
            prev_counters,
            prev_monotonic_s: 0.0,
            prev_suspended_s: 0.0,
            prev_rapl_packages: Vec::new(),
            dri_fd_cache: DriFdCache::new(),
            max_dt_secs: max_dt_secs.max(1.0),
        }
    }

    /// Samples current app counters, computes per-unit CPU delta over monotonic `dt_secs`,
    /// and attributes battery energy across active apps, Display & Backlight, SoC Idle,
    /// and Unattributed / Hardware & Idle.
    pub fn sample_delta(
        &mut self,
        power_w: f64,
        energy_full_wh: f64,
        is_discharging: bool,
    ) -> (Vec<AppDeltaUsage>, f64) {
        let now_mono = crate::battery::monotonic_secs();
        let now_susp = crate::battery::suspended_total_secs();
        let raw_dt = (now_mono - self.prev_monotonic_s).max(0.1);
        let slept_delta = (now_susp - self.prev_suspended_s).max(0.0);
        self.prev_monotonic_s = now_mono;
        self.prev_suspended_s = now_susp;

        let now_rapl = crate::battery::read_rapl_packages();
        let rapl_power_w = if raw_dt >= 0.5 {
            crate::battery::compute_rapl_delta_uj(&self.prev_rapl_packages, &now_rapl)
                .map(|duj| (duj as f64 / 1_000_000.0) / raw_dt)
                .filter(|&w| w > 0.05 && w < 200.0)
        } else {
            None
        };
        self.prev_rapl_packages = now_rapl;

        let cfg = crate::autopilot::load_autopilot_config();
        let current = read_all_app_counters_with_cache(&mut self.dri_fd_cache);
        let display_w = crate::battery::estimate_display_power_w();
        let hwmon_power_w = if rapl_power_w.is_none() {
            crate::battery::read_hardware_telemetry().hwmon_power_w
        } else {
            None
        };
        self.compute_delta_from_snapshots(
            current,
            SampleInput {
                raw_dt_secs: raw_dt,
                slept_delta_secs: slept_delta,
                power_w,
                energy_full_wh,
                is_discharging,
                raw_display_w: display_w,
                rapl_power_w,
                hwmon_power_w,
                cpu_w_per_core: cfg.calibrated_cpu_w_per_core,
                baseline_max_w: cfg.calibrated_baseline_w,
                rapl_idle_floor_w: cfg.calibrated_rapl_idle_w,
            },
        )
    }

    pub fn compute_delta_from_snapshots(
        &mut self,
        current: HashMap<String, RawAppCounter>,
        inp: SampleInput,
    ) -> (Vec<AppDeltaUsage>, f64) {
        if inp.slept_delta_secs >= 5.0 {
            self.prev_counters = current;
            return (Vec::new(), inp.raw_dt_secs.min(self.max_dt_secs));
        }

        let dt_secs = inp.raw_dt_secs.clamp(0.1, self.max_dt_secs);
        let new_unit_cap = (dt_secs * 2_000_000.0) as u64;
        let new_gpu_cap = (dt_secs * 2_000_000_000.0) as u64;
        let new_io_cap = (dt_secs * 512.0 * 1024.0 * 1024.0) as u64;

        let diff_map = |curr_map: &HashMap<String, u64>,
                        prev_map: &HashMap<String, u64>,
                        curr_total: u64,
                        prev_total: u64,
                        cap: u64|
         -> u64 {
            if !curr_map.is_empty() || !prev_map.is_empty() {
                let mut sum = 0u64;
                for (ukey, &u_curr) in curr_map {
                    let d = match prev_map.get(ukey) {
                        Some(&u_prev) if u_curr >= u_prev => u_curr - u_prev,
                        _ => u_curr.min(cap),
                    };
                    sum = sum.saturating_add(d);
                }
                sum
            } else {
                curr_total.saturating_sub(prev_total)
            }
        };

        let mut app_deltas = Vec::with_capacity(current.len());
        let mut total_weight: f64 = 0.0;

        for (name, curr) in &current {
            let (delta_usec, delta_gpu_ns, delta_io_bytes) =
                if let Some(prev) = self.prev_counters.get(name) {
                    (
                        diff_map(
                            &curr.unit_usage,
                            &prev.unit_usage,
                            curr.usage_usec,
                            prev.usage_usec,
                            new_unit_cap,
                        ),
                        diff_map(
                            &curr.unit_gpu_ns,
                            &prev.unit_gpu_ns,
                            curr.gpu_ns,
                            prev.gpu_ns,
                            new_gpu_cap,
                        ),
                        diff_map(
                            &curr.unit_io_bytes,
                            &prev.unit_io_bytes,
                            curr.io_bytes,
                            prev.io_bytes,
                            new_io_cap,
                        ),
                    )
                } else {
                    (
                        curr.usage_usec.min(new_unit_cap),
                        0, // Never spike GPU/IO on first-seen unit since fdinfo/io.stat are cumulative
                        0,
                    )
                };

            let cpu_secs = (delta_usec as f64) / 1_000_000.0;
            let gpu_secs = (delta_gpu_ns as f64) / 1_000_000_000.0;
            let io_mb = (delta_io_bytes as f64) / (1024.0 * 1024.0);
            let io_equiv_secs = (io_mb / 200.0).min(dt_secs * 0.5);
            let weight = cpu_secs + gpu_secs * 1.2 + io_equiv_secs;

            total_weight += weight;
            app_deltas.push((curr.clone(), delta_usec, delta_gpu_ns, delta_io_bytes, weight));
        }

        self.prev_counters = current;

        let effective_power_w = inp.power_w.max(0.0);
        let display_w = if inp.is_discharging {
            inp.raw_display_w.min(effective_power_w * 0.45)
        } else {
            0.0
        };
        let base_cap = if inp.baseline_max_w > 0.0 {
            inp.baseline_max_w
        } else {
            1.0
        };
        let baseline_w = if inp.is_discharging {
            base_cap.min((effective_power_w - display_w).max(0.0) * 0.45)
        } else {
            0.0
        };
        let app_pool_w = (effective_power_w - display_w - baseline_w).max(0.0);

        // Use hardware RAPL package energy or unprivileged hwmon PPT/GPU power when readable,
        // falling back to calibrated `cpu_w_per_core`, placing remaining non-compute draw into
        // `Unattributed / Hardware & Idle`.
        let activity_cores = total_weight / dt_secs;
        let w_per_core = if inp.cpu_w_per_core > 0.0 {
            inp.cpu_w_per_core
        } else {
            12.0
        };
        let hw_power_w = inp.rapl_power_w.or(inp.hwmon_power_w);
        let (raw_compute_w, app_confidence) = if let Some(hw_w) = hw_power_w {
            let hw_active_w = (hw_w - inp.rapl_idle_floor_w.max(0.0)).max(0.0);
            // Smooth ramp across 0..0.10 activity cores avoids a sharp cliff at low load while
            // still preventing idle background daemons from absorbing full package draw.
            let ramp = (activity_cores / 0.10).clamp(0.0, 1.0);
            let model_cap = activity_cores * w_per_core;
            let hw_blended = hw_active_w * ramp + hw_active_w.min(model_cap) * (1.0 - ramp);
            (hw_blended, Confidence::MeasuredTotalModelledSplit)
        } else {
            (activity_cores * w_per_core, Confidence::Modelled)
        };

        let attributed_app_w = if inp.is_discharging {
            app_pool_w.min(raw_compute_w)
        } else {
            0.0
        };
        let live_app_w = if inp.is_discharging {
            attributed_app_w
        } else {
            // On AC/Charging, battery drain stays 0.0 (never polluting battery drain tables),
            // while live watts remain visible for TUI `Live W` and `battery autopilot explain`.
            raw_compute_w.min(150.0)
        };
        let unattributed_w = if inp.is_discharging {
            (app_pool_w - attributed_app_w).max(0.0)
        } else {
            0.0
        };

        let interval_app_wh = attributed_app_w * (dt_secs / 3600.0);
        let full_wh = inp.energy_full_wh.max(10.0);
        let interval_app_batt_pct = (interval_app_wh / full_wh) * 100.0;

        let mut results = Vec::with_capacity(app_deltas.len() + 4);

        for (curr, d_usec, d_gpu_ns, d_io_bytes, weight) in app_deltas {
            let share = if total_weight > 0.0 {
                weight / total_weight
            } else {
                0.0
            };
            let cpu_secs = (d_usec as f64) / 1_000_000.0;
            let gpu_secs = (d_gpu_ns as f64) / 1_000_000_000.0;
            let live_cpu_pct = (cpu_secs / dt_secs) * 100.0;
            let live_gpu_pct = (gpu_secs / dt_secs) * 100.0;
            let io_mb_per_s = ((d_io_bytes as f64) / (1024.0 * 1024.0)) / dt_secs;
            let active_secs =
                if live_cpu_pct >= 0.15 || live_gpu_pct >= 0.5 || io_mb_per_s >= 0.5 {
                    dt_secs
                } else {
                    0.0
                };
            let batt_pct = interval_app_batt_pct * share;

            let (focused_battery_pct, focused_secs) = if curr.is_focused {
                (batt_pct, dt_secs)
            } else {
                (0.0, 0.0)
            };

            results.push(AppDeltaUsage {
                app_name: curr.app_name,
                category: curr.category,
                unit_hint: curr.unit_hint,
                battery_pct: batt_pct,
                focused_battery_pct,
                energy_wh: interval_app_wh * share,
                cpu_secs,
                active_secs,
                focused_secs,
                live_power_w: live_app_w * share,
                live_cpu_pct,
                live_gpu_pct,
                io_mb_per_s,
                memory_mb: (curr.memory_bytes as f64) / (1024.0 * 1024.0),
                pids_count: curr.pids_count,
                is_frozen: curr.is_frozen,
                is_focused: curr.is_focused,
                confidence: app_confidence,
            });
        }

        if inp.is_discharging && display_w > 0.05 {
            let disp_wh = display_w * (dt_secs / 3600.0);
            results.push(AppDeltaUsage {
                app_name: "Display & Backlight (est.)".to_string(),
                category: "System".to_string(),
                unit_hint: "sysfs-backlight".to_string(),
                battery_pct: (disp_wh / full_wh) * 100.0,
                focused_battery_pct: 0.0,
                energy_wh: disp_wh,
                cpu_secs: 0.0,
                active_secs: dt_secs,
                focused_secs: 0.0,
                live_power_w: display_w,
                live_cpu_pct: 0.0,
                live_gpu_pct: 0.0,
                io_mb_per_s: 0.0,
                memory_mb: 0.0,
                pids_count: 0,
                is_frozen: false,
                is_focused: false,
                confidence: Confidence::Estimated,
            });
        }

        let remaining_pool_w = if inp.is_discharging {
            (baseline_w + unattributed_w).max(0.0)
        } else {
            0.0
        };
        let soc_floor_w = if inp.is_discharging && inp.rapl_idle_floor_w > 0.05 {
            hw_power_w
                .map(|hw_w| hw_w.min(inp.rapl_idle_floor_w).min(remaining_pool_w))
                .filter(|&w| w > 0.05)
                .unwrap_or(0.0)
        } else {
            0.0
        };
        let residual_idle_w = (remaining_pool_w - soc_floor_w).max(0.0);

        if inp.is_discharging && soc_floor_w > 0.05 {
            let soc_wh = soc_floor_w * (dt_secs / 3600.0);
            results.push(AppDeltaUsage {
                app_name: "SoC & Hardware Idle (measured)".to_string(),
                category: "System".to_string(),
                unit_hint: "soc-idle-measured".to_string(),
                battery_pct: (soc_wh / full_wh) * 100.0,
                focused_battery_pct: 0.0,
                energy_wh: soc_wh,
                cpu_secs: 0.0,
                active_secs: dt_secs,
                focused_secs: 0.0,
                live_power_w: soc_floor_w,
                live_cpu_pct: 0.0,
                live_gpu_pct: 0.0,
                io_mb_per_s: 0.0,
                memory_mb: 0.0,
                pids_count: 0,
                is_frozen: false,
                is_focused: false,
                confidence: Confidence::MeasuredTotalModelledSplit,
            });
        }

        if inp.is_discharging && residual_idle_w > 0.05 {
            let idle_wh = residual_idle_w * (dt_secs / 3600.0);
            results.push(AppDeltaUsage {
                app_name: "Unattributed / Hardware & Idle".to_string(),
                category: "System".to_string(),
                unit_hint: "soc-idle".to_string(),
                battery_pct: (idle_wh / full_wh) * 100.0,
                focused_battery_pct: 0.0,
                energy_wh: idle_wh,
                cpu_secs: 0.0,
                active_secs: dt_secs,
                focused_secs: 0.0,
                live_power_w: residual_idle_w,
                live_cpu_pct: 0.0,
                live_gpu_pct: 0.0,
                io_mb_per_s: 0.0,
                memory_mb: 0.0,
                pids_count: 0,
                is_frozen: false,
                is_focused: false,
                confidence: Confidence::Estimated,
            });
        }

        results.sort_by(|a, b| {
            let score_a = a.live_cpu_pct + a.live_gpu_pct * 1.2;
            let score_b = b.live_cpu_pct + b.live_gpu_pct * 1.2;
            score_b
                .partial_cmp(&score_a)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        (results, dt_secs)
    }
}
