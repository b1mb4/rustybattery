use super::attribution::read_cgroup_u64;
use super::classify::normalize_cgroup_unit;
use super::Focus;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Detects the currently focused window's application name across Linux desktop environments:
/// 1. GNOME / Fedora / Ubuntu / Arch `uresourced` cgroup v2 boost (`cpu.weight > 100` or `memory.min > 0` in `app.slice`)
/// 2. Hyprland (`hyprctl activewindow -j`)
/// 3. Sway (`swaymsg -t get_tree`)
/// 4. KDE Plasma (`kdotool`)
/// 5. X11 / XWayland (`xprop -root _NET_ACTIVE_WINDOW`)
fn scan_focused_slice_dir(dir: &Path, focused: &mut HashSet<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let unit_name = entry.file_name().to_string_lossy().to_string();
        if unit_name.ends_with(".slice") {
            scan_focused_slice_dir(&path, focused);
            continue;
        }
        let weight = read_cgroup_u64(&path, "cpu.weight");
        if weight > 100 {
            if let Some((app_name, _)) = normalize_cgroup_unit(&unit_name, "app") {
                focused.insert(app_name);
            }
        }
    }
}

fn find_sway_focused_class(val: &serde_json::Value) -> Option<String> {
    if val.get("focused").and_then(|v| v.as_bool()) == Some(true) {
        if let Some(app_id) = val.get("app_id").and_then(|v| v.as_str()) {
            if !app_id.is_empty() {
                return Some(app_id.to_string());
            }
        }
        if let Some(cls) = val
            .get("window_properties")
            .and_then(|w| w.get("class"))
            .and_then(|v| v.as_str())
        {
            if !cls.is_empty() {
                return Some(cls.to_string());
            }
        }
    }
    for key in ["nodes", "floating_nodes"] {
        if let Some(arr) = val.get(key).and_then(|v| v.as_array()) {
            for child in arr {
                if let Some(found) = find_sway_focused_class(child) {
                    return Some(found);
                }
            }
        }
    }
    None
}

pub fn detect_focused_apps() -> Focus {
    let mut focused = HashSet::new();

    // 1. Check cgroup v2 `cpu.weight > 100` in user `app.slice` (set by `uresourced` on GNOME/systemd desktops)
    let uid = unsafe { libc::getuid() };
    let app_slice_path = PathBuf::from(format!(
        "/sys/fs/cgroup/user.slice/user-{uid}.slice/user@{uid}.service/app.slice"
    ));
    scan_focused_slice_dir(&app_slice_path, &mut focused);

    if !focused.is_empty() {
        return Focus::Known(focused);
    }

    static SUBPROC_FOCUS_CACHE: std::sync::Mutex<
        Option<(std::time::Instant, Focus)>,
    > = std::sync::Mutex::new(None);
    if let Ok(guard) = SUBPROC_FOCUS_CACHE.lock() {
        if let Some((ts, cached)) = &*guard {
            if ts.elapsed().as_millis() < 2500 {
                return cached.clone();
            }
        }
    }

    // 2. Check Hyprland (`HYPRLAND_INSTANCE_SIGNATURE`)
    if std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").is_some() {
        if let Ok(out) = Command::new("hyprctl").args(["activewindow", "-j"]).output() {
            if out.status.success() {
                if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                    if let Some(cls) = val.get("class").and_then(|v| v.as_str()) {
                        if let Some((app_name, _)) = normalize_cgroup_unit(cls, "app") {
                            focused.insert(app_name);
                        }
                    }
                }
            }
        }
    }

    // 3. Check Sway (`SWAYSOCK` via `swaymsg -t get_tree`)
    if focused.is_empty() && std::env::var_os("SWAYSOCK").is_some() {
        if let Ok(out) = Command::new("swaymsg").args(["-t", "get_tree"]).output() {
            if out.status.success() {
                if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                    if let Some(cls) = find_sway_focused_class(&val) {
                        if let Some((app_name, _)) = normalize_cgroup_unit(&cls, "app") {
                            focused.insert(app_name);
                        }
                    }
                }
            }
        }
    }

    // 4. Check KDE Plasma `kdotool` if available
    if focused.is_empty()
        && std::env::var("XDG_CURRENT_DESKTOP")
            .unwrap_or_default()
            .to_lowercase()
            .contains("kde")
    {
        if let Ok(out) = Command::new("kdotool")
            .args(["getactivewindow", "getwindowclassname"])
            .output()
        {
            if out.status.success() {
                let cls = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if let Some((app_name, _)) = normalize_cgroup_unit(&cls, "app") {
                    focused.insert(app_name);
                }
            }
        }
    }

    // 5. Check X11 `_NET_ACTIVE_WINDOW` via `xprop`
    if focused.is_empty() && std::env::var_os("DISPLAY").is_some() {
        if let Ok(out) = Command::new("xprop")
            .args(["-root", "_NET_ACTIVE_WINDOW"])
            .output()
        {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout);
                if let Some(win_id) = s.split_whitespace().last() {
                    if win_id.starts_with("0x") && win_id != "0x0" {
                        if let Ok(w_out) = Command::new("xprop")
                            .args(["-id", win_id, "WM_CLASS"])
                            .output()
                        {
                            let ws = String::from_utf8_lossy(&w_out.stdout);
                            if ws.contains('=') {
                                for part in ws.split('"').skip(1).step_by(2) {
                                    if let Some((app_name, _)) = normalize_cgroup_unit(part, "app")
                                    {
                                        focused.insert(app_name);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    let result = if focused.is_empty() {
        Focus::Unknown
    } else {
        Focus::Known(focused)
    };

    if let Ok(mut guard) = SUBPROC_FOCUS_CACHE.lock() {
        *guard = Some((std::time::Instant::now(), result.clone()));
    }

    result
}
