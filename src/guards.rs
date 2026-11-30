use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type GuardCacheMap = HashMap<String, (Instant, Option<&'static str>)>;
static GUARD_CACHE: Mutex<Option<GuardCacheMap>> = Mutex::new(None);
const GUARD_CACHE_TTL: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemdInhibitorEntry {
    pub who: String,
    pub pid: u32,
    pub comm: String,
}

#[derive(Debug, Default)]
struct SystemGuardSnapshot {
    pactl_sink_inputs: Option<String>,
    pactl_source_outputs: Option<String>,
    playerctl_status: Option<String>,
    systemd_inhibitors: Vec<SystemdInhibitorEntry>,
    gnome_inhibitor_apps: HashSet<String>,
}

type SnapshotCacheEntry = (Instant, Arc<SystemGuardSnapshot>);
static SNAPSHOT_CACHE: Mutex<Option<SnapshotCacheEntry>> = Mutex::new(None);
const SNAPSHOT_TTL: Duration = Duration::from_secs(15);

/// Walks `PPid` from the current process up to PID 1 and returns `true` if any ancestor
/// process normalizes to `target_app_name`. Prevents freezing the terminal hosting `battery`.
pub fn is_terminal_ancestor_app(target_app_name: &str) -> bool {
    let mut pid = unsafe { libc::getpid() } as u32;
    for _ in 0..16 {
        if pid <= 1 {
            break;
        }
        let pid_dir = PathBuf::from(format!("/proc/{pid}"));
        if let Ok(comm) = fs::read_to_string(pid_dir.join("comm")) {
            let comm = comm.trim();
            let (app_name, _) = crate::apps::resolve_proc_app_name(&pid_dir, comm);
            if app_name.eq_ignore_ascii_case(target_app_name) {
                return true;
            }
        }
        let Ok(status) = fs::read_to_string(pid_dir.join("status")) else {
            break;
        };
        let mut ppid = 0u32;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("PPid:") {
                ppid = rest.trim().parse::<u32>().unwrap_or(0);
                break;
            }
        }
        if ppid == 0 || ppid == pid {
            break;
        }
        pid = ppid;
    }
    false
}

fn collect_pids(cgroup_dirs: &[PathBuf]) -> HashSet<u32> {
    let mut pids = HashSet::new();
    for dir in cgroup_dirs {
        if let Ok(s) = fs::read_to_string(dir.join("cgroup.procs")) {
            for line in s.lines() {
                if let Ok(p) = line.trim().parse::<u32>() {
                    pids.insert(p);
                }
            }
        }
    }
    pids
}

fn has_open_webcam(pids: &HashSet<u32>) -> bool {
    for &pid in pids {
        let fd_dir = PathBuf::from(format!("/proc/{pid}/fd"));
        let Ok(entries) = fs::read_dir(fd_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if let Ok(target) = fs::read_link(entry.path()) {
                let s = target.to_string_lossy();
                if s.starts_with("/dev/video") {
                    return true;
                }
            }
        }
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioGuardState {
    Active,
    Inactive,
    Unknown,
}

fn allow_audio_name_fallback(pids: &HashSet<u32>, cgroup_dirs: &[PathBuf]) -> bool {
    if pids.is_empty() {
        return true;
    }
    cgroup_dirs.iter().any(|p| {
        let s = p.to_string_lossy().to_lowercase();
        s.contains("flatpak") || s.contains("snap")
    })
}

/// Parses `pactl list sink-inputs` or `source-outputs` block-by-block and returns `true`
/// if any uncorked stream block belongs to a PID in `pids` (or matches `app_name` when
/// `allow_name_fallback` is true for sandboxed/empty-PID apps).
pub fn pactl_output_has_active_stream_for_pids(
    text: &str,
    pids: &HashSet<u32>,
    app_name: &str,
    allow_name_fallback: bool,
) -> bool {
    let lower_app = app_name.trim().to_lowercase();
    for block in text.split("\n\n") {
        let lower_block = block.to_lowercase();
        if lower_block.contains("corked: yes") {
            continue;
        }
        for line in block.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("application.process.id =") {
                let p_str = rest.trim().trim_matches('"');
                if let Ok(p) = p_str.parse::<u32>() {
                    if pids.contains(&p) {
                        return true;
                    }
                }
            }
            if allow_name_fallback && !lower_app.is_empty() {
                if let Some(val) = trimmed
                    .strip_prefix("application.name =")
                    .or_else(|| trimmed.strip_prefix("application.process.binary ="))
                {
                    let lower_val = val.trim().trim_matches('"').to_lowercase();
                    if !lower_val.is_empty()
                        && (lower_val.contains(&lower_app)
                            || (lower_val.len() >= 3 && lower_app.contains(&lower_val))
                            || lower_app
                                .split_whitespace()
                                .any(|tok| tok.len() >= 3 && lower_val.contains(tok)))
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Parses `playerctl -a -f "{{playerName}}\t{{status}}" status` output for an app.
pub fn parse_playerctl_playing_for_app(output: &str, app_name: &str) -> bool {
    let lower_app = app_name.trim().to_lowercase();
    if lower_app.is_empty() {
        return false;
    }
    for line in output.lines() {
        let Some((player, status)) = line.split_once('\t') else {
            continue;
        };
        if !status.trim().eq_ignore_ascii_case("playing") {
            continue;
        }
        let lower_player = player.trim().to_lowercase();
        let player_base = lower_player.split('.').next().unwrap_or(&lower_player);
        if !player_base.is_empty()
            && (lower_player.contains(&lower_app)
                || (player_base.len() >= 3 && lower_app.contains(player_base)))
        {
            return true;
        }
    }
    false
}

/// Parses `systemd-inhibit --list --no-legend --no-pager` rows into structured `(who, pid, comm)`
/// entries so guard matching uses exact PID / normalized app names instead of substring search.
pub fn parse_systemd_inhibit_list(text: &str) -> Vec<SystemdInhibitorEntry> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("WHO ")
            || trimmed.ends_with("inhibitors listed.")
            || trimmed.starts_with("No inhibitors")
        {
            continue;
        }
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        if tokens.len() < 5 {
            continue;
        }
        // Locate `<UID:u32> <USER> <PID:u32> <COMM>` so multi-word WHO values like "GNOME Shell" parse cleanly.
        for i in 1..tokens.len().saturating_sub(3) {
            if tokens[i].parse::<u32>().is_ok() {
                if let Ok(pid) = tokens[i + 2].parse::<u32>() {
                    let who = tokens[..i].join(" ");
                    let comm = tokens[i + 3].to_string();
                    if !who.is_empty() {
                        out.push(SystemdInhibitorEntry { who, pid, comm });
                    }
                    break;
                }
            }
        }
    }
    out
}

/// Matches a `systemd-inhibit` entry list against a specific app by exact PID or normalized name.
pub fn matches_systemd_inhibitor(
    entries: &[SystemdInhibitorEntry],
    app_name: &str,
    pids: &HashSet<u32>,
) -> bool {
    let target = app_name.trim();
    if target.is_empty() {
        return false;
    }
    for e in entries {
        if pids.contains(&e.pid) {
            return true;
        }
        if e.who.eq_ignore_ascii_case(target) {
            return true;
        }
        if let Some((norm_comm, _)) = crate::apps::normalize_cgroup_unit(&e.comm, "app") {
            if norm_comm.eq_ignore_ascii_case(target) {
                return true;
            }
        }
        if let Some((norm_who, _)) = crate::apps::normalize_cgroup_unit(&e.who, "app") {
            if norm_who.eq_ignore_ascii_case(target) {
                return true;
            }
        }
    }
    false
}

/// Extracts GNOME SessionManager inhibitor object paths from `GetInhibitors()` GVariant output.
pub fn parse_gnome_inhibitor_paths(raw: &str) -> Vec<String> {
    let mut paths = Vec::new();
    let mut rest = raw;
    while let Some(start) = rest.find('\'') {
        rest = &rest[start + 1..];
        let Some(end) = rest.find('\'') else {
            break;
        };
        let candidate = &rest[..end];
        if candidate.starts_with("/org/gnome/SessionManager/Inhibitor") {
            paths.push(candidate.to_string());
        }
        rest = &rest[end + 1..];
    }
    paths
}

/// Parses a single-string GVariant tuple like `('net.waterfox.waterfox',)` from `gdbus`.
pub fn parse_gnome_gvariant_string(raw: &str) -> Option<String> {
    let start = raw.find('\'')?;
    let rest = &raw[start + 1..];
    let end = rest.rfind('\'')?;
    let val = rest[..end].trim();
    (!val.is_empty()).then(|| val.to_string())
}

/// Parses a `uint32` GVariant tuple like `(uint32 8,)` or `(4,)` from `gdbus`.
pub fn parse_gnome_gvariant_u32(raw: &str) -> Option<u32> {
    let inner = raw
        .trim()
        .trim_start_matches('(')
        .trim_end_matches(')')
        .trim_end_matches(',')
        .trim();
    inner.split_whitespace().last()?.parse::<u32>().ok()
}

/// Normalizes a GNOME inhibitor `app_id` (reverse-DNS like `net.waterfox.waterfox` or executable
/// path like `/.../antigravity`) into the canonical RustyBattery app name.
pub fn normalize_inhibitor_app_id(raw_app_id: &str) -> Option<String> {
    let trimmed = raw_app_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if trimmed.contains('/') {
        Path::new(trimmed)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| trimmed.to_string())
    } else {
        trimmed.to_string()
    };
    crate::apps::normalize_cgroup_unit(&candidate, "app")
        .map(|(name, _)| name)
        .or(Some(candidate))
}

fn collect_gnome_inhibitor_apps() -> HashSet<String> {
    let mut apps = HashSet::new();
    let Ok(out) = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "org.gnome.SessionManager",
            "--object-path",
            "/org/gnome/SessionManager",
            "--method",
            "org.gnome.SessionManager.GetInhibitors",
        ])
        .output()
    else {
        return apps;
    };
    if !out.status.success() {
        return apps;
    }

    for obj_path in parse_gnome_inhibitor_paths(&String::from_utf8_lossy(&out.stdout))
        .into_iter()
        .take(32)
    {
        let flags_ok = Command::new("gdbus")
            .args([
                "call",
                "--session",
                "--dest",
                "org.gnome.SessionManager",
                "--object-path",
                &obj_path,
                "--method",
                "org.gnome.SessionManager.Inhibitor.GetFlags",
            ])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| parse_gnome_gvariant_u32(&String::from_utf8_lossy(&o.stdout)))
            // Bit 4 = inhibit suspend, bit 8 = inhibit idle
            .is_some_and(|flags| (flags & 12) != 0);
        if !flags_ok {
            continue;
        }
        if let Ok(app_out) = Command::new("gdbus")
            .args([
                "call",
                "--session",
                "--dest",
                "org.gnome.SessionManager",
                "--object-path",
                &obj_path,
                "--method",
                "org.gnome.SessionManager.Inhibitor.GetAppId",
            ])
            .output()
        {
            if app_out.status.success() {
                if let Some(raw_id) =
                    parse_gnome_gvariant_string(&String::from_utf8_lossy(&app_out.stdout))
                {
                    if let Some(norm) = normalize_inhibitor_app_id(&raw_id) {
                        apps.insert(norm.to_lowercase());
                    }
                    apps.insert(raw_id.to_lowercase());
                }
            }
        }
    }
    apps
}

fn get_system_guard_snapshot() -> Arc<SystemGuardSnapshot> {
    if let Ok(guard) = SNAPSHOT_CACHE.lock() {
        if let Some((ts, snap)) = &*guard {
            if ts.elapsed() < SNAPSHOT_TTL {
                return Arc::clone(snap);
            }
        }
    }

    let pactl_sink_inputs = Command::new("pactl")
        .args(["list", "sink-inputs"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string());

    let pactl_source_outputs = Command::new("pactl")
        .args(["list", "source-outputs"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string());

    let playerctl_status = Command::new("playerctl")
        .args(["-a", "-f", "{{playerName}}\t{{status}}", "status"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string());

    let systemd_inhibitors = Command::new("systemd-inhibit")
        .args(["--list", "--no-legend", "--no-pager"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| parse_systemd_inhibit_list(&String::from_utf8_lossy(&o.stdout)))
        .unwrap_or_default();

    let gnome_inhibitor_apps = collect_gnome_inhibitor_apps();

    let snap = Arc::new(SystemGuardSnapshot {
        pactl_sink_inputs,
        pactl_source_outputs,
        playerctl_status,
        systemd_inhibitors,
        gnome_inhibitor_apps,
    });
    if let Ok(mut guard) = SNAPSHOT_CACHE.lock() {
        *guard = Some((Instant::now(), Arc::clone(&snap)));
    }
    snap
}

fn has_active_alsa_or_pulse_audio(
    snap: &SystemGuardSnapshot,
    app_name: &str,
    pids: &HashSet<u32>,
    allow_name_fallback: bool,
) -> AudioGuardState {
    // 1. Fast procfs check: `/proc/asound/card*/pcm*/sub*/status` lists `state: RUNNING` and `owner_pid`
    if let Ok(cards) = fs::read_dir("/proc/asound") {
        for card in cards.flatten() {
            if !card.file_name().to_string_lossy().starts_with("card") {
                continue;
            }
            let Ok(pcms) = fs::read_dir(card.path()) else {
                continue;
            };
            for pcm in pcms.flatten() {
                if !pcm.file_name().to_string_lossy().starts_with("pcm") {
                    continue;
                }
                let Ok(subs) = fs::read_dir(pcm.path()) else {
                    continue;
                };
                for sub in subs.flatten() {
                    if let Ok(st) = fs::read_to_string(sub.path().join("status")) {
                        if st.contains("state: RUNNING") {
                            for line in st.lines() {
                                if let Some(rest) = line.trim().strip_prefix("owner_pid") {
                                    let pid_str = rest.trim_start_matches([':', ' ']).trim();
                                    if let Ok(p) = pid_str.parse::<u32>() {
                                        if pids.contains(&p) {
                                            return AudioGuardState::Active;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 2. Check cached PipeWire / PulseAudio sink-inputs & source-outputs per stream block by PID
    let mut any_pactl_ok = false;
    for text in [&snap.pactl_sink_inputs, &snap.pactl_source_outputs]
        .into_iter()
        .flatten()
    {
        any_pactl_ok = true;
        if pactl_output_has_active_stream_for_pids(text, pids, app_name, allow_name_fallback) {
            return AudioGuardState::Active;
        }
    }

    if any_pactl_ok {
        AudioGuardState::Inactive
    } else {
        AudioGuardState::Unknown
    }
}

/// Checks if `app_name` has any active safety guard (hosts current terminal, active audio/mic stream,
/// open webcam `/dev/video*`, active MPRIS playback, or per-app systemd/GNOME inhibitor),
/// reusing a shared 15s system snapshot and caching per-app results for 30s.
pub fn check_freeze_guards(app_name: &str, cgroup_dirs: &[PathBuf]) -> Option<&'static str> {
    if let Ok(guard) = GUARD_CACHE.lock() {
        if let Some(map) = &*guard {
            if let Some((ts, res)) = map.get(app_name) {
                if ts.elapsed() < GUARD_CACHE_TTL {
                    return *res;
                }
            }
        }
    }

    let result = if is_terminal_ancestor_app(app_name) {
        Some("hosts current terminal session")
    } else {
        let snap = get_system_guard_snapshot();
        let pids = collect_pids(cgroup_dirs);
        let fallback = allow_audio_name_fallback(&pids, cgroup_dirs);
        if has_open_webcam(&pids) {
            Some("active camera (/dev/video*) in use")
        } else if snap
            .playerctl_status
            .as_deref()
            .is_some_and(|out| parse_playerctl_playing_for_app(out, app_name))
        {
            Some("active MPRIS media playback")
        } else {
            match has_active_alsa_or_pulse_audio(&snap, app_name, &pids, fallback) {
                AudioGuardState::Active => Some("active audio playback/recording stream"),
                AudioGuardState::Unknown => {
                    Some("audio guard unavailable (pactl failed — failing closed)")
                }
                AudioGuardState::Inactive => {
                    if matches_systemd_inhibitor(&snap.systemd_inhibitors, app_name, &pids) {
                        Some("holds active systemd inhibitor lock")
                    } else if snap
                        .gnome_inhibitor_apps
                        .contains(&app_name.trim().to_lowercase())
                    {
                        Some("holds GNOME session idle/suspend inhibitor")
                    } else {
                        None
                    }
                }
            }
        }
    };

    if let Ok(mut guard) = GUARD_CACHE.lock() {
        let map = guard.get_or_insert_with(HashMap::new);
        if map.len() > 64 {
            map.retain(|_, (ts, _)| ts.elapsed() < GUARD_CACHE_TTL);
        }
        map.insert(app_name.to_string(), (Instant::now(), result));
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pactl_block_parser_ignores_corked_stream_from_other_app() {
        // F-5 verification: a paused stream from App A must not hide an active stream from App B (PID 4242)
        let sample = "\
Sink Input #11
\tCorked: yes
\tProperties:
\t\tapplication.name = \"Firefox\"
\t\tapplication.process.id = \"1001\"

Sink Input #12
\tCorked: no
\tProperties:
\t\tapplication.name = \"Zen\"
\t\tapplication.process.id = \"4242\"
";
        let mut pids = HashSet::new();
        pids.insert(4242);
        assert!(pactl_output_has_active_stream_for_pids(
            sample,
            &pids,
            "Zen Browser",
            false
        ));

        let mut other_pids = HashSet::new();
        other_pids.insert(1001);
        assert!(!pactl_output_has_active_stream_for_pids(
            sample,
            &other_pids,
            "Firefox",
            true
        ));
    }

    #[test]
    fn pactl_name_fallback_applies_only_when_enabled() {
        let sample = "\
Sink Input #77
\tCorked: no
\tProperties:
\t\tapplication.name = \"Firefox\"
\t\tapplication.process.binary = \"firefox-bin\"
\t\tapplication.process.id = \"9999\"
";
        let mut wrong_pids = HashSet::new();
        wrong_pids.insert(1234);

        // Regular app with known PIDs does not false-match by name alone
        assert!(!pactl_output_has_active_stream_for_pids(
            sample,
            &wrong_pids,
            "Firefox",
            false
        ));
        // Sandboxed Flatpak/Snap app (or empty PID set) falls back to name/binary matching
        assert!(pactl_output_has_active_stream_for_pids(
            sample,
            &wrong_pids,
            "Firefox",
            true
        ));
        assert!(allow_audio_name_fallback(
            &wrong_pids,
            &[PathBuf::from(
                "/sys/fs/cgroup/user.slice/app-flatpak-org.mozilla.firefox-1.scope"
            )]
        ));
        assert!(!allow_audio_name_fallback(
            &wrong_pids,
            &[PathBuf::from(
                "/sys/fs/cgroup/user.slice/app-firefox.slice"
            )]
        ));
    }

    #[test]
    fn playerctl_parser_matches_playing_app_only() {
        let output = "spotify\tPaused\nzen\tPlaying\nfirefox.instance42\tPlaying\n";
        assert!(!parse_playerctl_playing_for_app(output, "Spotify"));
        assert!(parse_playerctl_playing_for_app(output, "Zen Browser"));
        assert!(parse_playerctl_playing_for_app(output, "Firefox"));
        assert!(!parse_playerctl_playing_for_app(output, "Discord"));
    }

    #[test]
    fn systemd_inhibit_parser_avoids_substring_false_positives() {
        let sample = "\
ModemManager    0    root            1140  ModemManager    sleep  ModemManager needs to reset devices  delay
NetworkManager  0    root            1561  NetworkManager  sleep  NetworkManager needs to turn off     delay
GNOME Shell     1000 user            13251 gnome-shell     sleep  GNOME needs to lock the screen       delay
Firefox         1000 user            4242  firefox         idle   Playing video                        block
";
        let entries = parse_systemd_inhibit_list(sample);
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[2].who, "GNOME Shell");
        assert_eq!(entries[2].pid, 13251);

        let empty_pids = HashSet::new();
        // Short app names must NOT false-match NetworkManager / ModemManager / reasons
        assert!(!matches_systemd_inhibitor(&entries, "net", &empty_pids));
        assert!(!matches_systemd_inhibitor(&entries, "mode", &empty_pids));
        assert!(!matches_systemd_inhibitor(&entries, "Obsidian", &empty_pids));
        // Real matching by name or exact PID works
        assert!(matches_systemd_inhibitor(&entries, "Firefox", &empty_pids));
        assert!(matches_systemd_inhibitor(&entries, "GNOME Shell", &empty_pids));
        let mut pid_set = HashSet::new();
        pid_set.insert(4242);
        assert!(matches_systemd_inhibitor(&entries, "CustomBrowser", &pid_set));
    }

    #[test]
    fn gnome_inhibitor_parsers_handle_paths_flags_and_app_ids() {
        let paths = parse_gnome_inhibitor_paths(
            "([objectpath '/org/gnome/SessionManager/Inhibitor58', '/org/gnome/SessionManager/Inhibitor222'],)",
        );
        assert_eq!(
            paths,
            [
                "/org/gnome/SessionManager/Inhibitor58",
                "/org/gnome/SessionManager/Inhibitor222",
            ]
        );
        assert_eq!(
            parse_gnome_gvariant_string("('net.waterfox.waterfox',)\n").as_deref(),
            Some("net.waterfox.waterfox")
        );
        assert_eq!(parse_gnome_gvariant_u32("(uint32 8,)\n"), Some(8));
        assert_eq!(parse_gnome_gvariant_u32("(uint32 4,)"), Some(4));
        assert_eq!(
            normalize_inhibitor_app_id("net.waterfox.waterfox").as_deref(),
            Some("Waterfox")
        );
        assert_eq!(
            normalize_inhibitor_app_id("/home/user/Downloads/Antigravity/antigravity").as_deref(),
            Some("Antigravity")
        );
    }
}
