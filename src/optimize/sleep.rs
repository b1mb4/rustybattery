use super::freeze::{parse_systemd_duration_ms, read_u64_file};
use anyhow::Result;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone)]
pub struct S2IdleStatus {
    pub mem_sleep: String,
    pub lid_closed: bool,
    pub suspend_success: u64,
    pub suspend_fail: u64,
    pub bluetooth_unblocked: bool,
    pub noisy_wakeups: Vec<(String, String)>,
    pub hibernate_delay_configured: bool,
    pub hibernate_delay_value: Option<String>,
    pub lid_switch_hibernate: bool,
    pub disk_swap_gb: f64,
    pub ram_gb: f64,
    pub resume_param_configured: bool,
    pub persistent_port_fix_installed: bool,
    pub external_usb_devices: Vec<String>,
    pub pcie_pm_on_count: usize,
}

pub fn parse_noisy_acpi_wakeups(content: &str, want_enabled: bool) -> Vec<(String, String)> {
    let marker = if want_enabled { "*enabled" } else { "*disabled" };
    let mut out = Vec::new();
    for line in content.lines().skip(1) {
        if !line.contains(marker) {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        let Some(&dev) = parts.first() else {
            continue;
        };
        let is_noisy = dev.starts_with("XHC")
            || dev.starts_with("EHC")
            || dev.starts_with("NHI")
            || dev.starts_with("GPP")
            || dev.starts_with("GP1")
            || dev.starts_with("PTXH");
        if is_noisy {
            let sysfs_node = parts.get(3).copied().unwrap_or("").to_string();
            out.push((dev.to_string(), sysfs_node));
        }
    }
    out
}

pub fn scan_noisy_acpi_wakeups() -> Vec<(String, String)> {
    let Ok(content) = fs::read_to_string("/proc/acpi/wakeup") else {
        return Vec::new();
    };
    parse_noisy_acpi_wakeups(&content, true)
}

pub fn scan_disabled_noisy_acpi_wakeups() -> Vec<(String, String)> {
    let Ok(content) = fs::read_to_string("/proc/acpi/wakeup") else {
        return Vec::new();
    };
    parse_noisy_acpi_wakeups(&content, false)
}

/// Idempotently sets noisy ACPI wakeup devices to `target_enabled` (`false` = disable, `true` = enable),
/// checking `/proc/acpi/wakeup` before writing so calling it twice never flips devices the wrong way.
pub fn set_acpi_wakeups_state(devices: &[String], target_enabled: bool) -> Result<usize> {
    let current_matching: Vec<String> = if target_enabled {
        scan_disabled_noisy_acpi_wakeups()
    } else {
        scan_noisy_acpi_wakeups()
    }
    .into_iter()
    .map(|(d, _)| d)
    .filter(|d| devices.contains(d))
    .collect();

    if current_matching.is_empty() {
        return Ok(0);
    }

    let mut toggled = 0usize;
    for dev in &current_matching {
        if fs::write("/proc/acpi/wakeup", format!("{dev}\n")).is_ok() {
            toggled += 1;
        }
    }
    if toggled == current_matching.len() {
        return Ok(toggled);
    }

    // Use `sudo -n tee /proc/acpi/wakeup` passing device names on stdin (no shell command string)
    let mut sudo_ok = true;
    for dev in &current_matching {
        use std::io::Write;
        use std::process::Stdio;
        let Ok(mut child) = Command::new("sudo")
            .args(["-n", "tee", "/proc/acpi/wakeup"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            sudo_ok = false;
            break;
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(format!("{dev}\n").as_bytes());
        }
        if !child.wait().map(|s| s.success()).unwrap_or(false) {
            sudo_ok = false;
            break;
        }
    }
    if sudo_ok {
        return Ok(current_matching.len());
    }

    let verb = if target_enabled {
        "Re-enabling"
    } else {
        "Disabling"
    };
    let devs_str = current_matching.join(" ");
    anyhow::bail!(
        "{verb} ACPI wakeups requires root (note: resets on reboot). Run:\n  for d in {devs_str}; do echo $d | sudo tee /proc/acpi/wakeup; done"
    )
}

pub fn disable_noisy_acpi_wakeups(devices: &[String]) -> Result<usize> {
    set_acpi_wakeups_state(devices, false)
}

pub fn parse_systemd_key_value(content: &str, key: &str) -> Option<String> {
    let mut found = None;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if let Some((k, v)) = trimmed.split_once('=') {
            let val = v.trim();
            if k.trim() == key && !val.is_empty() {
                found = Some(val.to_string());
            }
        }
    }
    found
}

fn read_systemd_config_key(main_file: &str, dropin_dir: &str, key: &str) -> Option<String> {
    let mut val = fs::read_to_string(main_file)
        .ok()
        .and_then(|s| parse_systemd_key_value(&s, key));
    if let Ok(entries) = fs::read_dir(dropin_dir) {
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("conf"))
            .collect();
        paths.sort();
        for p in paths {
            if let Some(v) = fs::read_to_string(&p)
                .ok()
                .and_then(|s| parse_systemd_key_value(&s, key))
            {
                val = Some(v);
            }
        }
    }
    val
}

pub fn parse_disk_swap_kb(proc_swaps: &str) -> u64 {
    let mut total_kb = 0u64;
    for line in proc_swaps.lines().skip(1) {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }
        if parts[0].starts_with("/dev/zram") {
            continue;
        }
        if let Ok(kb) = parts[2].parse::<u64>() {
            total_kb = total_kb.saturating_add(kb);
        }
    }
    total_kb
}

fn read_ram_total_gb() -> f64 {
    let Ok(meminfo) = fs::read_to_string("/proc/meminfo") else {
        return 0.0;
    };
    for line in meminfo.lines() {
        if let Some(kb) = line
            .strip_prefix("MemTotal:")
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|v| v.parse::<u64>().ok())
        {
            return kb as f64 / (1024.0 * 1024.0);
        }
    }
    0.0
}

fn scan_external_usb_devices() -> Vec<String> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/bus/usb/devices") else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with("usb") || name.contains(':') {
            continue;
        }
        let dev_class = fs::read_to_string(path.join("bDeviceClass"))
            .unwrap_or_default()
            .trim()
            .to_string();
        if dev_class == "09" {
            continue;
        }
        let product = fs::read_to_string(path.join("product"))
            .unwrap_or_default()
            .trim()
            .to_string();
        let lower = product.to_lowercase();
        if lower.contains("webcam")
            || lower.contains("camera")
            || lower.contains("wireless_device")
            || lower.contains("bluetooth")
            || lower.contains("fingerprint")
        {
            continue;
        }
        let vid = fs::read_to_string(path.join("idVendor"))
            .unwrap_or_default()
            .trim()
            .to_string();
        let pid = fs::read_to_string(path.join("idProduct"))
            .unwrap_or_default()
            .trim()
            .to_string();
        if vid.is_empty() && product.is_empty() {
            continue;
        }
        let wakeup = fs::read_to_string(path.join("power/wakeup"))
            .unwrap_or_default()
            .trim()
            .to_string();
        let label = if product.is_empty() {
            format!("{name} ({vid}:{pid})")
        } else {
            format!("{name}: {product} ({vid}:{pid})")
        };
        if wakeup == "enabled" {
            out.push(format!("{label} [wakeup=enabled]"));
        } else {
            out.push(label);
        }
    }
    out.sort();
    out
}

fn count_pcie_endpoints_pm_on() -> usize {
    let Ok(entries) = fs::read_dir("/sys/bus/pci/devices") else {
        return 0;
    };
    let mut count = 0usize;
    for entry in entries.flatten() {
        let p = entry.path();
        let class_hex = fs::read_to_string(p.join("class"))
            .unwrap_or_default()
            .trim()
            .to_string();
        // Check NVMe (0x0108), Wi-Fi/Network (0x02), Display/GPU (0x03), Audio (0x0403), USB (0x0c03/0x0c0a)
        let relevant = class_hex.starts_with("0x0108")
            || class_hex.starts_with("0x02")
            || class_hex.starts_with("0x03")
            || class_hex.starts_with("0x0403")
            || class_hex.starts_with("0x0c03")
            || class_hex.starts_with("0x0c0a");
        if !relevant {
            continue;
        }
        let ctrl = fs::read_to_string(p.join("power/control"))
            .unwrap_or_default()
            .trim()
            .to_string();
        if ctrl == "on" {
            count += 1;
        }
    }
    count
}

pub fn inspect_s2idle_status() -> S2IdleStatus {
    let mem_sleep = fs::read_to_string("/sys/power/mem_sleep")
        .unwrap_or_else(|_| "unknown".to_string())
        .trim()
        .to_string();
    let lid_closed = crate::autopilot::is_lid_closed();
    let suspend_success = read_u64_file(Path::new("/sys/power/suspend_stats/success"));
    let suspend_fail = read_u64_file(Path::new("/sys/power/suspend_stats/fail"));
    let bluetooth_unblocked = crate::autopilot::is_bluetooth_unblocked();
    let noisy_wakeups = scan_noisy_acpi_wakeups();
    let hibernate_delay_value = read_systemd_config_key(
        "/etc/systemd/sleep.conf",
        "/etc/systemd/sleep.conf.d",
        "HibernateDelaySec",
    );
    let hibernate_delay_configured = hibernate_delay_value.is_some();
    let lid_switch_val = read_systemd_config_key(
        "/etc/systemd/logind.conf",
        "/etc/systemd/logind.conf.d",
        "HandleLidSwitch",
    );
    let lid_switch_hibernate = lid_switch_val
        .as_deref()
        .is_some_and(|v| v == "suspend-then-hibernate" || v == "hibernate");
    let disk_swap_gb = fs::read_to_string("/proc/swaps")
        .map(|s| parse_disk_swap_kb(&s) as f64 / (1024.0 * 1024.0))
        .unwrap_or(0.0);
    let ram_gb = read_ram_total_gb();
    let resume_param_configured = fs::read_to_string("/proc/cmdline")
        .map(|s| s.split_whitespace().any(|tok| tok.starts_with("resume=")))
        .unwrap_or(false);
    let persistent_port_fix_installed =
        Path::new("/etc/udev/rules.d/99-rustybattery-port-power.rules").exists()
            && Path::new("/etc/systemd/system/rustybattery-acpi-wakeup.service").exists();
    let external_usb_devices = scan_external_usb_devices();
    let pcie_pm_on_count = count_pcie_endpoints_pm_on();

    S2IdleStatus {
        mem_sleep,
        lid_closed,
        suspend_success,
        suspend_fail,
        bluetooth_unblocked,
        noisy_wakeups,
        hibernate_delay_configured,
        hibernate_delay_value,
        lid_switch_hibernate,
        disk_swap_gb,
        ram_gb,
        resume_param_configured,
        persistent_port_fix_installed,
        external_usb_devices,
        pcie_pm_on_count,
    }
}

/// Validates a systemd `HibernateDelaySec=` timespan string against a strict allowlist so it can
/// never inject shell commands or extra directives into the generated root setup script.
pub fn validate_hibernate_delay(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok("2h".to_string());
    }
    if trimmed.len() > 32
        || trimmed.contains(['\n', '\r', '\0', '\'', '"', '`', '$', ';', '&', '|', '\\'])
    {
        anyhow::bail!("Invalid hibernate delay '{trimmed}': unsafe characters or too long");
    }
    let normalized = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    let Some(ms) = parse_systemd_duration_ms(&normalized) else {
        anyhow::bail!(
            "Invalid hibernate delay '{trimmed}': expected a systemd timespan like '2h', '90min', or '1h 30m'"
        );
    };
    if !(60_000..=7 * 86_400_000).contains(&ms) {
        anyhow::bail!("Hibernate delay '{normalized}' must be between 1min and 7d");
    }
    Ok(normalized)
}

/// Generates an auditable, idempotent root shell script that:
/// 1. Persistently stops USB/USB4/PCIe ports from draining or waking during lid-closed sleep
///    (udev runtime PM + wakeup disable rules, boot-time ACPI wakeup service, and pre-suspend hook).
/// 2. Configures `HandleLidSwitch=suspend-then-hibernate` + `HibernateDelaySec=<delay>` so the
///    laptop automatically transitions from s2idle into 0 W hibernation after the configured delay.
/// 3. Automatically provisions a real disk swapfile (with `resume=` + `resume_offset=` + dracut
///    `resume` module) if the system only has RAM-based `zram` swap.
pub fn generate_system_sleep_fix_script(hibernate_delay: &str) -> Result<String> {
    let delay = validate_hibernate_delay(hibernate_delay)?;
    Ok(format!(
        r##"#!/usr/bin/env bash
set -euo pipefail

# RustyBattery Persistent Lid-Closed Port-Power & Suspend-Then-Hibernate Setup
# Usage:
#   sudo bash "$0"            # Install persistent port-power fix + {delay} suspend-then-hibernate
#   sudo bash "$0" --uninstall # Revert all system changes made by this script

UDEV_RULE="/etc/udev/rules.d/99-rustybattery-port-power.rules"
WAKEUP_SVC="/etc/systemd/system/rustybattery-acpi-wakeup.service"
SLEEP_HOOK="/usr/lib/systemd/system-sleep/99-rustybattery-port-suspend"
SLEEP_DROPIN="/etc/systemd/sleep.conf.d/99-rustybattery.conf"
LOGIND_DROPIN="/etc/systemd/logind.conf.d/99-rustybattery.conf"
DRACUT_CONF="/etc/dracut.conf.d/99-rustybattery-resume.conf"
SWAP_MARKER="# rustybattery-hibernate-swap"

if [[ "${{EUID:-$(id -u)}}" -ne 0 ]]; then
  echo "Please run as root: sudo bash $0 $*" >&2
  exit 1
fi

if [[ "${{1:-}}" == "--uninstall" ]]; then
  echo "Reverting RustyBattery system sleep & port-power configuration..."
  systemctl disable --now rustybattery-acpi-wakeup.service 2>/dev/null || true
  rm -f "$UDEV_RULE" "$WAKEUP_SVC" "$SLEEP_HOOK" "$SLEEP_DROPIN" "$LOGIND_DROPIN" "$DRACUT_CONF"
  udevadm control --reload-rules 2>/dev/null || true
  systemctl daemon-reload 2>/dev/null || true
  systemctl kill -s HUP systemd-logind 2>/dev/null || true

  if grep -q '\.hibernate-swapfile' /etc/fstab 2>/dev/null; then
    SWAPFILE=$(awk '$1 ~ /\.hibernate-swapfile$/ {{print $1; exit}}' /etc/fstab)
    if [[ -n "${{SWAPFILE:-}}" ]]; then
      swapoff "$SWAPFILE" 2>/dev/null || true
      rm -f "$SWAPFILE"
    fi
    sed -i "\|$SWAP_MARKER|d; \|\.hibernate-swapfile|d" /etc/fstab
    if command -v grubby >/dev/null 2>&1; then
      grubby --update-kernel=ALL --remove-args="resume resume_offset" 2>/dev/null || true
    fi
    if command -v dracut >/dev/null 2>&1; then
      dracut --force --kver "$(uname -r)" 2>/dev/null || true
    fi
  fi
  echo "Done. Reboot to restore default kernel wakeup/resume state."
  exit 0
fi

echo "[1/5] Installing persistent USB/USB4/PCIe port runtime-PM & wakeup-disable udev rules..."
cat > "$UDEV_RULE" << 'EOF'
# Disable wakeup and enable runtime auto-suspend on USB/USB4/XHCI controllers
ACTION=="add|change", SUBSYSTEM=="pci", ATTR{{class}}=="0x0c03*", TEST=="power/control", ATTR{{power/control}}="auto"
ACTION=="add|change", SUBSYSTEM=="pci", ATTR{{class}}=="0x0c03*", TEST=="power/wakeup", ATTR{{power/wakeup}}="disabled"
ACTION=="add|change", SUBSYSTEM=="pci", ATTR{{class}}=="0x0c0a*", TEST=="power/control", ATTR{{power/control}}="auto"
ACTION=="add|change", SUBSYSTEM=="pci", ATTR{{class}}=="0x0c0a*", TEST=="power/wakeup", ATTR{{power/wakeup}}="disabled"

# Enable runtime auto-suspend on NVMe, Wi-Fi, and HDA Audio PCIe endpoints
ACTION=="add|change", SUBSYSTEM=="pci", ATTR{{class}}=="0x0108*", TEST=="power/control", ATTR{{power/control}}="auto"
ACTION=="add|change", SUBSYSTEM=="pci", ATTR{{class}}=="0x0280*", TEST=="power/control", ATTR{{power/control}}="auto"
ACTION=="add|change", SUBSYSTEM=="pci", ATTR{{class}}=="0x0403*", TEST=="power/control", ATTR{{power/control}}="auto"

# Prevent external USB-C/USB-A peripherals (audio dongles, hubs, etc.) from holding ports awake
ACTION=="add|change", SUBSYSTEM=="usb", ENV{{DEVTYPE}}=="usb_device", TEST=="power/control", ATTR{{power/control}}="auto"
ACTION=="add|change", SUBSYSTEM=="usb", ENV{{DEVTYPE}}=="usb_device", TEST=="power/wakeup", ATTR{{power/wakeup}}="disabled"
EOF
udevadm control --reload-rules
udevadm trigger --subsystem-match=usb --subsystem-match=pci || true

echo "[2/5] Installing pre-suspend & boot-time port power-gating hook..."
mkdir -p /usr/lib/systemd/system-sleep
cat > "$SLEEP_HOOK" << 'EOF'
#!/usr/bin/env bash
if [[ "${{1:-}}" == "pre" ]]; then
  for dev in $(awk 'NR>1 && /\*enabled/ && /^(XHC|EHC|NHI|GPP|GP1|PTXH)/ {{print $1}}' /proc/acpi/wakeup); do
    echo "$dev" > /proc/acpi/wakeup 2>/dev/null || true
  done
  for f in /sys/bus/usb/devices/*/power/wakeup; do
    [[ -w "$f" ]] && echo disabled > "$f" 2>/dev/null || true
  done
  for f in /sys/bus/usb/devices/*/power/control; do
    [[ -w "$f" ]] && echo auto > "$f" 2>/dev/null || true
  done
  for d in /sys/bus/pci/devices/*; do
    cls=$(cat "$d/class" 2>/dev/null || true)
    if [[ "$cls" == 0x0c03* || "$cls" == 0x0c0a* ]]; then
      [[ -w "$d/power/wakeup" ]] && echo disabled > "$d/power/wakeup" 2>/dev/null || true
      [[ -w "$d/power/control" ]] && echo auto > "$d/power/control" 2>/dev/null || true
    fi
  done
fi
EOF
chmod 0755 "$SLEEP_HOOK"

echo "[3/5] Installing boot-time ACPI noisy-wakeup hygiene service..."
cat > "$WAKEUP_SVC" << 'EOF'
[Unit]
Description=RustyBattery - Disable noisy USB/PCIe ACPI wakeup triggers for s2idle
After=local-fs.target

[Service]
Type=oneshot
ExecStart=/usr/lib/systemd/system-sleep/99-rustybattery-port-suspend pre
RemainAfterExit=yes

[Install]
WantedBy=multi-user.target
EOF
systemctl daemon-reload
systemctl enable --now rustybattery-acpi-wakeup.service

echo "[4/5] Configuring systemd suspend-then-hibernate after {delay} of lid-closed sleep..."
mkdir -p /etc/systemd/sleep.conf.d /etc/systemd/logind.conf.d
cat > "$SLEEP_DROPIN" << 'EOF'
[Sleep]
AllowSuspend=yes
AllowHibernation=yes
AllowSuspendThenHibernate=yes
HibernateDelaySec={delay}
EOF

cat > "$LOGIND_DROPIN" << 'EOF'
[Login]
HandleLidSwitch=suspend-then-hibernate
HandleLidSwitchExternalPower=suspend
EOF
systemctl kill -s HUP systemd-logind 2>/dev/null || true

echo "[5/5] Checking real disk swap & kernel resume parameters for hibernation..."
RAM_KB=$(awk '/^MemTotal:/ {{print $2}}' /proc/meminfo)
DISK_SWAP_KB=$(awk 'NR>1 && $1 !~ /^\/dev\/zram/ {{sum += $3}} END {{print sum+0}}' /proc/swaps)
NEED_REBOOT=0

if (( DISK_SWAP_KB < RAM_KB )); then
  SWAP_GB=$(( (RAM_KB + 1048575) / 1048576 + 2 ))
  MIN_FREE_KB=$(( (SWAP_GB + 10) * 1048576 ))
  TARGET_MOUNT=""
  BEST_AVAIL=0
  # Prefer a non-removable internal ext4/xfs partition with plenty of headroom (never fill a tight root FS or USB drive)
  while IFS=$'\t' read -r fs_src fs_type fs_avail fs_mnt; do
    if [[ "$fs_src" == /dev/* && ( "$fs_type" == "ext4" || "$fs_type" == "xfs" ) ]]; then
      base_dev=$(lsblk -no PKNAME "$fs_src" 2>/dev/null | head -n1 || true)
      if [[ -n "$base_dev" && -r "/sys/block/$base_dev/removable" ]]; then
        if [[ "$(cat "/sys/block/$base_dev/removable" 2>/dev/null || echo 0)" == "1" ]]; then
          continue
        fi
      fi
      if (( fs_avail >= MIN_FREE_KB && fs_avail > BEST_AVAIL )); then
        BEST_AVAIL="$fs_avail"
        TARGET_MOUNT="$fs_mnt"
      fi
    fi
  done < <(findmnt -rn -b -o SOURCE,FSTYPE,AVAIL,TARGET -t ext4,xfs 2>/dev/null | awk 'BEGIN{{OFS="\t"}} {{avail_kb=int($3/1024); $3=avail_kb; tgt=$4; for(i=5;i<=NF;i++) tgt=tgt" "$i; print $1,$2,$3,tgt}}')

  if [[ -z "$TARGET_MOUNT" ]]; then
    echo "WARNING: No ext4/xfs partition with >= $((SWAP_GB + 10)) GiB free found for a ${{SWAP_GB}}G hibernate swapfile." >&2
    echo "         Port power-saving and sleep.conf/logind.conf ARE installed, but hibernation requires >= ${{SWAP_GB}}G disk swap." >&2
    exit 0
  fi

  SWAPFILE="${{TARGET_MOUNT%/}}/.hibernate-swapfile"
  echo "  -> Creating ${{SWAP_GB}} GiB hibernate swapfile at $SWAPFILE (zram stays primary at pri=100; disk swap at pri=10)..."
  if [[ ! -f "$SWAPFILE" ]]; then
    dd if=/dev/zero of="$SWAPFILE" bs=1M count=$((SWAP_GB * 1024)) status=progress
    chmod 0600 "$SWAPFILE"
    mkswap "$SWAPFILE"
  fi
  if command -v chcon >/dev/null 2>&1; then
    chcon -t swapfile_t "$SWAPFILE" 2>/dev/null || true
  fi
  if command -v semanage >/dev/null 2>&1; then
    semanage fcontext -a -t swapfile_t "$SWAPFILE" 2>/dev/null || true
    restorecon -v "$SWAPFILE" 2>/dev/null || true
  fi

  if ! grep -q '\.hibernate-swapfile' /etc/fstab; then
    printf '%s\n%s none swap defaults,pri=10,nofail,x-systemd.requires-mounts-for=%s 0 0\n' \
      "$SWAP_MARKER" "$SWAPFILE" "$TARGET_MOUNT" >> /etc/fstab
  fi
  swapon "$SWAPFILE" 2>/dev/null || true

  SWAP_UUID=$(findmnt -no UUID --target "$TARGET_MOUNT")
  RESUME_OFFSET=$(filefrag -v "$SWAPFILE" | awk '$1=="0:" {{gsub(/\.\./,"",$4); print $4; exit}}')
  if [[ -n "$SWAP_UUID" && "$RESUME_OFFSET" =~ ^[0-9]+$ && "$RESUME_OFFSET" -gt 0 ]]; then
    mkdir -p /etc/dracut.conf.d
    echo 'add_dracutmodules+=" resume "' > "$DRACUT_CONF"
    if command -v grubby >/dev/null 2>&1; then
      grubby --update-kernel=ALL --remove-args="resume resume_offset" 2>/dev/null || true
      grubby --update-kernel=ALL --args="resume=UUID=$SWAP_UUID resume_offset=$RESUME_OFFSET"
    fi
    if command -v dracut >/dev/null 2>&1; then
      echo "  -> Rebuilding initramfs with resume support for kernel $(uname -r)..."
      dracut --force --kver "$(uname -r)"
    fi
    NEED_REBOOT=1
    echo "  -> Configured kernel resume=UUID=$SWAP_UUID resume_offset=$RESUME_OFFSET"
  else
    echo "WARNING: Could not compute swapfile resume_offset automatically; check 'filefrag -v $SWAPFILE'." >&2
  fi
else
  echo "  -> Disk swap already >= RAM ($((DISK_SWAP_KB / 1048576)) GiB)."
fi

echo ""
echo "RustyBattery persistent port-power & {delay} suspend-then-hibernate setup complete!"
if (( NEED_REBOOT == 1 )); then
  echo "IMPORTANT: Reboot once so the new kernel resume= parameters take effect before testing hibernation."
fi
"##
    ))
}

pub fn write_system_sleep_fix_script(hibernate_delay: &str) -> Result<PathBuf> {
    let script = generate_system_sleep_fix_script(hibernate_delay)?;
    let base = dirs::data_local_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("rustybattery");
    fs::create_dir_all(&base)?;
    crate::paths::set_private_dir_mode(&base);
    let path = base.join("setup-lid-sleep.sh");
    fs::write(&path, script)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o700));
    }
    Ok(path)
}
