use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum MatchMode {
    #[default]
    Token,
    Exact,
    Substring,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserAppRule {
    pub pattern: String,
    pub name: String,
    pub category: String,
    #[serde(rename = "match", default)]
    pub match_mode: MatchMode,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct UserAppsFile {
    pub rules: Vec<UserAppRule>,
}

type UserAppsCacheEntry = (Instant, Option<SystemTime>, Arc<Vec<UserAppRule>>);
static USER_APPS_CACHE: Mutex<Option<UserAppsCacheEntry>> = Mutex::new(None);
static APPS_RULES_ERROR: Mutex<Option<String>> = Mutex::new(None);

pub fn last_apps_rules_error() -> Option<String> {
    APPS_RULES_ERROR.lock().ok().and_then(|g| g.clone())
}

pub fn user_apps_file_path() -> PathBuf {
    let dir = dirs::config_dir()
        .unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("/tmp"))
                .join(".config")
        })
        .join("rustybattery");
    dir.join("apps.toml")
}

pub fn parse_user_app_rules_str(content: &str) -> anyhow::Result<Vec<UserAppRule>> {
    let parsed: UserAppsFile = toml::from_str(content)?;
    Ok(parsed.rules)
}

pub fn load_user_app_rules() -> Arc<Vec<UserAppRule>> {
    let now = Instant::now();
    if let Ok(guard) = USER_APPS_CACHE.lock() {
        if let Some((last_checked, _, rules)) = &*guard {
            if last_checked.elapsed() < Duration::from_secs(2) {
                return Arc::clone(rules);
            }
        }
    }

    let path = user_apps_file_path();
    let mtime = fs::metadata(&path).and_then(|m| m.modified()).ok();
    if let Ok(mut guard) = USER_APPS_CACHE.lock() {
        if let Some((last_checked, cached_mtime, rules)) = &mut *guard {
            if *cached_mtime == mtime {
                *last_checked = now;
                return Arc::clone(rules);
            }
        }
    }

    let prev_rules = USER_APPS_CACHE
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|(_, _, r)| Arc::clone(r)))
        .unwrap_or_else(|| Arc::new(Vec::new()));

    let rules = match fs::read_to_string(path) {
        Ok(content) => match parse_user_app_rules_str(&content) {
            Ok(parsed) => {
                if let Ok(mut err_g) = APPS_RULES_ERROR.lock() {
                    *err_g = None;
                }
                Arc::new(parsed)
            }
            Err(e) => {
                if let Ok(mut err_g) = APPS_RULES_ERROR.lock() {
                    *err_g = Some(format!("{e:#}"));
                }
                prev_rules
            }
        },
        Err(_) => {
            if let Ok(mut err_g) = APPS_RULES_ERROR.lock() {
                *err_g = None;
            }
            Arc::new(Vec::new())
        }
    };

    if let Ok(mut guard) = USER_APPS_CACHE.lock() {
        *guard = Some((now, mtime, Arc::clone(&rules)));
    }
    rules
}


fn strip_systemd_launcher_prefixes(raw: &str) -> String {
    let mut base = raw
        .trim_end_matches(".scope")
        .trim_end_matches(".service")
        .trim_end_matches(".slice")
        .to_string();

    if let Some(idx) = base.find('@') {
        base.truncate(idx);
    }

    // Strip `dbus-:1.<N>-` prefix (e.g. `dbus-:1.2-org.gnome.Nautilus@0.service`)
    if let Some(rest) = base.strip_prefix("dbus-:") {
        if let Some(dash_idx) = rest.find('-') {
            base = rest[dash_idx + 1..].to_string();
        }
    }

    for prefix in [
        "app-flatpak-",
        "app-gnome-",
        "app-kde-",
        "app-plasma-",
        "app-systemd-",
        "app-",
    ] {
        if let Some(rest) = base.strip_prefix(prefix) {
            base = rest.to_string();
            break;
        }
    }

    if let Some(idx) = base.rfind('-') {
        let tail = &base[idx + 1..];
        if tail.len() >= 3 && tail.chars().all(|c| c.is_ascii_hexdigit()) {
            base.truncate(idx);
        }
    }
    base
}

fn has_token(tokens: &[&str], target: &str) -> bool {
    tokens.contains(&target)
}

/// Converts a raw systemd unit name, Snap scope, Flatpak scope, or process command across any Linux
/// distribution (Ubuntu, Fedora, Arch, Debian, openSUSE, NixOS, Alpine, Void, etc.) into a
/// human-friendly `(AppName, Category)` pair.
pub fn normalize_cgroup_unit(unit_raw: &str, slice_type: &str) -> Option<(String, String)> {
    let user_rules = load_user_app_rules();
    normalize_cgroup_unit_with_rules(unit_raw, slice_type, &user_rules)
}

pub fn normalize_cgroup_unit_with_rules(
    unit_raw: &str,
    slice_type: &str,
    user_rules: &[UserAppRule],
) -> Option<(String, String)> {
    let unit = unit_raw.trim();
    if unit.is_empty()
        || unit.starts_with("cgroup.")
        || unit.starts_with("cpu.")
        || unit.starts_with("io.")
        || unit.starts_with("memory.")
        || unit.starts_with("pids.")
        || unit.starts_with("irq.")
        || unit.ends_with(".socket")
        || unit == "init.scope"
    {
        return None;
    }

    let unescaped = unit
        .replace("\\x2d", "-")
        .replace("\\x2e", ".")
        .replace("\\x40", "@");

    let stripped = strip_systemd_launcher_prefixes(&unescaped);
    let lower = stripped.to_lowercase();
    let tokens: Vec<&str> = lower
        .split(['-', '_', '.', '@', '/'])
        .filter(|s| !s.is_empty())
        .collect();

    // 0. User-configured override rules from `~/.config/rustybattery/apps.toml`
    for rule in user_rules {
        let pat = rule.pattern.trim().to_lowercase();
        if pat.is_empty() {
            continue;
        }
        let matched = match rule.match_mode {
            MatchMode::Exact => lower == pat,
            MatchMode::Token => lower == pat || has_token(&tokens, &pat),
            MatchMode::Substring => lower.contains(&pat),
        };
        if matched {
            return Some((rule.name.clone(), rule.category.clone()));
        }
    }

    // 1. Web Browsers
    if lower.contains("waterfox") {
        return Some(("Waterfox".to_string(), "Browser".to_string()));
    }
    if lower.contains("librewolf") {
        return Some(("LibreWolf".to_string(), "Browser".to_string()));
    }
    if lower.contains("floorp") {
        return Some(("Floorp Browser".to_string(), "Browser".to_string()));
    }
    if lower.contains("zen_browser")
        || lower.contains("zen-browser")
        || lower.contains("app.zen_browser")
    {
        return Some(("Zen Browser".to_string(), "Browser".to_string()));
    }
    if has_token(&tokens, "firefox") {
        return Some(("Firefox".to_string(), "Browser".to_string()));
    }
    if lower.contains("vivaldi") {
        return Some(("Vivaldi".to_string(), "Browser".to_string()));
    }
    if has_token(&tokens, "opera") {
        return Some(("Opera".to_string(), "Browser".to_string()));
    }
    if lower.contains("thorium") {
        return Some(("Thorium Browser".to_string(), "Browser".to_string()));
    }
    if has_token(&tokens, "chromium") {
        return Some(("Chromium".to_string(), "Browser".to_string()));
    }
    if (has_token(&tokens, "chrome") || lower.contains("google-chrome"))
        && !lower.contains("chrome-remote-desktop")
        && !lower.contains("chromecast")
    {
        return Some(("Google Chrome".to_string(), "Browser".to_string()));
    }
    if has_token(&tokens, "brave") {
        return Some(("Brave Browser".to_string(), "Browser".to_string()));
    }
    if lower.contains("epiphany") || lower.contains("org.gnome.epiphany") {
        return Some(("GNOME Web".to_string(), "Browser".to_string()));
    }

    // 2. IDEs, Editors & Development Tools
    if lower.contains("antigravity") {
        return Some(("Antigravity".to_string(), "Development".to_string()));
    }
    if lower.contains("cursor")
        && !lower.contains("xcursor")
        && !lower.contains("wayland-cursor")
    {
        return Some(("Cursor IDE".to_string(), "Development".to_string()));
    }
    if (lower.contains("code")
        && (lower.contains("visual")
            || lower.contains("vscode")
            || lower.contains("app-gnome-code")
            || lower.contains("snap.code")
            || lower == "code"))
        || lower.contains("vscodium")
    {
        return Some(("VS Code".to_string(), "Development".to_string()));
    }
    if lower.contains("zed") && (lower.starts_with("app-") || lower.contains("dev.zed")) {
        return Some(("Zed Editor".to_string(), "Development".to_string()));
    }
    if lower.contains("jetbrains")
        || lower.contains("intellij")
        || lower.contains("pycharm")
        || lower.contains("clion")
        || lower.contains("webstorm")
        || lower.contains("goland")
        || lower.contains("rustrover")
    {
        return Some(("JetBrains IDE".to_string(), "Development".to_string()));
    }
    if lower.contains("nvim") || lower.contains("neovim") {
        return Some(("Neovim".to_string(), "Development".to_string()));
    }
    if lower.contains("emacs") {
        return Some(("Emacs".to_string(), "Development".to_string()));
    }
    if lower.contains("docker")
        || lower.contains("containerd")
        || lower.contains("podman")
        || lower.contains("buildkit")
    {
        return Some(("Docker / Containers".to_string(), "Development".to_string()));
    }
    if lower.contains("ollama") {
        return Some(("Ollama AI Server".to_string(), "Development".to_string()));
    }
    if lower.contains("prometheus") || lower.contains("alertmanager") || lower.contains("grafana") {
        return Some(("Prometheus / Metrics".to_string(), "Development".to_string()));
    }
    if lower.contains("mysqld")
        || lower.contains("mariadb")
        || lower.contains("postgres")
        || lower.contains("redis-server")
        || lower.contains("mongod")
    {
        return Some((
            "Database Server (SQL/NoSQL)".to_string(),
            "Development".to_string(),
        ));
    }

    // 3. Terminals
    if lower.contains("ghostty") {
        return Some(("Ghostty".to_string(), "Terminal".to_string()));
    }
    if lower.contains("kitty") {
        return Some(("Kitty Terminal".to_string(), "Terminal".to_string()));
    }
    if lower.contains("alacritty") {
        return Some(("Alacritty".to_string(), "Terminal".to_string()));
    }
    if lower.contains("wezterm") {
        return Some(("WezTerm".to_string(), "Terminal".to_string()));
    }
    if lower.contains("konsole") {
        return Some(("KDE Konsole".to_string(), "Terminal".to_string()));
    }
    if lower.contains("foot")
        && (lower.starts_with("app-") || lower == "foot" || lower == "footclient")
    {
        return Some(("Foot Terminal".to_string(), "Terminal".to_string()));
    }
    if lower.contains("tilix")
        || lower.contains("terminator")
        || lower.contains("xfce4-terminal")
        || lower.contains("cosmic-term")
    {
        return Some(("Terminal Emulator".to_string(), "Terminal".to_string()));
    }
    if lower.contains("gnome-terminal")
        || lower.contains("org.gnome.terminal")
        || lower.contains("ptyxis")
        || lower.contains("kgx")
    {
        return Some(("GNOME Terminal".to_string(), "Terminal".to_string()));
    }

    // 4. Productivity, Notes & Office
    if lower.contains("obsidian") {
        return Some(("Obsidian".to_string(), "Productivity".to_string()));
    }
    if lower.contains("notion")
        || lower.contains("logseq")
        || lower.contains("joplin")
        || lower.contains("anytype")
    {
        return Some(("Notes & Knowledge".to_string(), "Productivity".to_string()));
    }
    if lower.contains("libreoffice")
        || lower.contains("soffice.bin")
        || lower.contains("onlyoffice")
    {
        return Some(("Office Suite".to_string(), "Productivity".to_string()));
    }
    if lower.contains("thunderbird") || lower.contains("geary") || lower.contains("mailspring") {
        return Some(("Mail Client".to_string(), "Productivity".to_string()));
    }

    // 5. Desktop Environments & Window Managers
    if lower.contains("org.gnome.shell")
        && !lower.contains("calendar")
        && !lower.contains("notifications")
        || lower == "gnome-shell"
    {
        return Some(("GNOME Shell".to_string(), "Desktop UI".to_string()));
    }
    if lower.contains("plasmashell")
        || lower.contains("kwin_wayland")
        || lower.contains("kwin_x11")
        || lower.contains("plasma-")
        || lower.contains("kded")
    {
        return Some(("KDE Plasma Desktop".to_string(), "Desktop UI".to_string()));
    }
    if lower.contains("hyprland") {
        return Some(("Hyprland Compositor".to_string(), "Desktop UI".to_string()));
    }
    if lower == "sway" || lower.contains("swaybg") || lower.contains("swaync") {
        return Some(("Sway Compositor".to_string(), "Desktop UI".to_string()));
    }
    if lower.contains("cosmic-comp")
        || lower.contains("cosmic-panel")
        || lower.contains("cosmic-applets")
    {
        return Some(("COSMIC Desktop".to_string(), "Desktop UI".to_string()));
    }
    if lower.contains("waybar")
        || lower.contains("polybar")
        || has_token(&tokens, "eww")
        || has_token(&tokens, "ags")
    {
        return Some((
            "Status Bar (Waybar/Polybar)".to_string(),
            "Desktop UI".to_string(),
        ));
    }
    if lower == "xorg"
        || lower == "xwayland"
        || has_token(&tokens, "picom")
        || has_token(&tokens, "i3")
        || has_token(&tokens, "bspwm")
        || has_token(&tokens, "awesome")
        || lower.contains("xfwm4")
        || lower.contains("xfce4-")
        || lower.contains("cinnamon")
        || has_token(&tokens, "marco")
    {
        return Some((
            "Window Manager / XServer".to_string(),
            "Desktop UI".to_string(),
        ));
    }
    if lower.contains("org.gnome.settingsdaemon") || lower.contains("gnome-session") {
        return Some((
            "GNOME Settings & Session".to_string(),
            "Desktop UI".to_string(),
        ));
    }
    if lower.contains("xdg-desktop-portal")
        || lower.contains("xdg-document-portal")
        || lower.contains("flatpak-portal")
        || lower.contains("flatpak-session")
    {
        return Some(("XDG Desktop Portals".to_string(), "Desktop UI".to_string()));
    }
    if lower.contains("ibus") || lower.contains("fcitx") {
        return Some((
            "Input Method (IBus/Fcitx)".to_string(),
            "Desktop UI".to_string(),
        ));
    }

    // 6. Audio, Video & Media
    if lower.contains("pipewire") || lower.contains("wireplumber") || lower.contains("pulseaudio") {
        return Some((
            "PipeWire / PulseAudio".to_string(),
            "Audio & Media".to_string(),
        ));
    }
    if lower.contains("spotify") {
        return Some(("Spotify".to_string(), "Audio & Media".to_string()));
    }
    if lower.contains("vlc") {
        return Some(("VLC Media Player".to_string(), "Audio & Media".to_string()));
    }
    if lower.contains("mpv") || lower.contains("celluloid") || lower.contains("haruna") {
        return Some(("mpv Video Player".to_string(), "Audio & Media".to_string()));
    }
    if lower.contains("obs") && (lower.contains("studio") || lower == "obs") {
        return Some(("OBS Studio".to_string(), "Audio & Media".to_string()));
    }

    // 7. Chat & Social
    if lower.contains("telegram") {
        return Some(("Telegram".to_string(), "Social & Chat".to_string()));
    }
    if lower.contains("discord")
        || lower.contains("vesktop")
        || lower.contains("armcord")
        || lower.contains("webcord")
    {
        return Some(("Discord".to_string(), "Social & Chat".to_string()));
    }
    if lower.contains("slack") {
        return Some(("Slack".to_string(), "Social & Chat".to_string()));
    }
    if lower.contains("signal") {
        return Some(("Signal Desktop".to_string(), "Social & Chat".to_string()));
    }
    if lower.contains("zoom") || lower.contains("teams") {
        return Some((
            "Video Conferencing".to_string(),
            "Social & Chat".to_string(),
        ));
    }

    // 8. Gaming
    if lower.contains("steam")
        || lower.contains("gamescope")
        || lower.contains("lutris")
        || lower.contains("heroic")
        || lower.contains("mangohud")
    {
        return Some(("Steam / Gaming".to_string(), "Gaming".to_string()));
    }

    // 9. Connectivity & Background Daemons
    if lower.contains("rustybattery") {
        return Some(("RustyBattery".to_string(), "Background".to_string()));
    }
    if lower.contains("kdeconnect") {
        return Some(("KDE Connect".to_string(), "Connectivity".to_string()));
    }
    if lower.contains("blueman") || lower.contains("bluetooth") || lower.contains("obex") {
        return Some(("Bluetooth".to_string(), "Connectivity".to_string()));
    }
    if lower.contains("networkmanager")
        || lower.contains("wpa_supplicant")
        || lower.contains("iwd")
        || lower.contains("systemd-resolved")
        || lower.contains("systemd-networkd")
        || lower.contains("tailscaled")
        || lower.contains("wireguard")
        || lower.contains("openvpn")
    {
        return Some(("Network & Wi-Fi".to_string(), "System".to_string()));
    }
    if lower.contains("gnome-software")
        || lower.contains("plasma-discover")
        || lower.contains("packagekit")
        || lower.contains("fwupd")
        || has_token(&tokens, "snapd")
        || has_token(&tokens, "dnf")
        || has_token(&tokens, "apt")
        || lower.contains("unattended-upgrade")
        || has_token(&tokens, "pacman")
    {
        return Some(("Package & Store Manager".to_string(), "System".to_string()));
    }
    if lower.contains("localsearch")
        || lower.contains("tracker-miner")
        || lower.contains("baloo_file")
        || lower.contains("kde-baloo")
    {
        return Some(("Desktop File Indexer".to_string(), "Background".to_string()));
    }
    if lower.contains("evolution-")
        || lower.contains("calendarserver")
        || lower.contains("akonadi")
    {
        return Some((
            "Calendar & Contacts Sync".to_string(),
            "Background".to_string(),
        ));
    }
    if lower.contains("gvfs") || lower.contains("udisks") || has_token(&tokens, "kio") {
        return Some(("Storage & Virtual FS".to_string(), "Background".to_string()));
    }
    if has_token(&tokens, "dbus")
        || lower.starts_with("dbus-daemon")
        || lower.starts_with("dbus-broker")
    {
        return Some(("D-Bus Message Broker".to_string(), "System".to_string()));
    }
    if lower.contains("upower")
        || lower.contains("power-profiles-daemon")
        || lower.contains("thermald")
        || lower.contains("tuned")
        || lower.contains("tlp")
        || lower.contains("auto-cpufreq")
    {
        return Some(("Power Management".to_string(), "System".to_string()));
    }
    if lower.contains("systemd-journald")
        || lower.contains("systemd-udevd")
        || lower.contains("systemd-logind")
        || lower.contains("systemd-oomd")
        || lower.contains("auditd")
        || lower.contains("rsyslog")
    {
        return Some(("System Core & Logging".to_string(), "System".to_string()));
    }
    if has_token(&tokens, "gdm")
        || has_token(&tokens, "gdm3")
        || lower.starts_with("gdm-")
        || has_token(&tokens, "sddm")
        || has_token(&tokens, "lightdm")
        || has_token(&tokens, "greetd")
    {
        return Some(("Display Manager".to_string(), "System".to_string()));
    }
    if lower.contains("polkit")
        || lower.contains("accounts-daemon")
        || lower.contains("sssd")
        || lower.contains("uresourced")
        || lower.contains("rtkit")
        || lower.contains("gnome-keyring")
        || lower.contains("kwalletd")
        || lower.contains("gcr-ssh-agent")
        || lower.contains("freedesktop.secrets")
        || lower == "secrets"
        || lower.contains("onlineaccounts")
        || lower.contains("goa-daemon")
        || lower.contains("goa-identity")
        || lower.contains("gnome.identity")
        || lower == "identity"
    {
        return Some(("Security, Auth & Keyring".to_string(), "System".to_string()));
    }
    if lower.contains("dconf")
        || lower.contains("screensaver")
        || lower.contains("shell.notifications")
        || lower.contains("freedesktop.notifications")
        || lower.contains("atspi")
        || lower.contains("at-spi")
        || lower.contains("permission-store")
    {
        return Some((
            "GNOME Settings & Session".to_string(),
            "Desktop UI".to_string(),
        ));
    }

    let mut base = stripped;

    if let Some(rest) = base.strip_prefix("snap.") {
        let segs: Vec<&str> = rest.split('.').collect();
        if let Some(&first) = segs.first() {
            base = first.to_string();
        }
    }

    if base.contains('.') {
        let parts: Vec<&str> = base
            .split('.')
            .filter(|s| {
                let l = s.to_lowercase();
                !l.is_empty()
                    && l != "org"
                    && l != "com"
                    && l != "net"
                    && l != "io"
                    && l != "md"
                    && l != "dev"
                    && l != "app"
                    && l != "client"
                    && l != "desktop"
                    && l != "freedesktop"
                    && l != "gnome"
                    && l != "kde"
                    && !l.chars().all(|c| c.is_ascii_digit() || c == '-')
            })
            .collect();
        if let Some(&last) = parts.last() {
            base = last.to_string();
        }
    }

    let cleaned = base.replace(['-', '_'], " ").trim().to_string();
    if cleaned.is_empty() {
        return None;
    }

    let pretty = cleaned
        .split_whitespace()
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                None => String::new(),
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ");

    let category = match slice_type {
        "app" => "App",
        "session" => "Desktop UI",
        "background" => "Background",
        _ => "System",
    }
    .to_string();

    Some((pretty, category))
}

pub fn resolve_proc_app_name(pid_dir: &Path, comm: &str) -> (String, String) {
    let cmdline = fs::read_to_string(pid_dir.join("cmdline"))
        .unwrap_or_default()
        .replace('\0', " ");
    let first_bin = cmdline
        .split_whitespace()
        .next()
        .and_then(|arg| Path::new(arg).file_name())
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();

    if matches!(
        comm,
        "Isolated Web Co"
            | "Web Content"
            | "WebExtensions"
            | "Privileged Cont"
            | "RDD Process"
            | "Socket Process"
            | "Utility Process"
    ) {
        if first_bin.contains("waterfox") {
            return ("Waterfox".to_string(), "Browser".to_string());
        } else if first_bin.contains("librewolf") {
            return ("LibreWolf".to_string(), "Browser".to_string());
        } else if first_bin == "zen" || first_bin.contains("zen-browser") {
            return ("Zen Browser".to_string(), "Browser".to_string());
        } else {
            return ("Firefox".to_string(), "Browser".to_string());
        }
    }

    if !first_bin.is_empty() {
        if let Some(pair) = normalize_cgroup_unit(&first_bin, "app") {
            return pair;
        }
    }

    normalize_cgroup_unit(comm, "app").unwrap_or_else(|| (comm.to_string(), "App".to_string()))
}
