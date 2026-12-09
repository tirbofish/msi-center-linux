//! Reading and writing the hardware: msi-ec sysfs, battery, AC, dGPU.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// msi-ec's platform device (performance/fan modes, cooler boost, webcam, sensors).
pub const EC: &str = "/sys/devices/platform/msi-ec";

pub fn read(path: impl AsRef<Path>) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_owned())
}

pub fn read_num(path: impl AsRef<Path>) -> Option<i64> {
    read(path)?.parse().ok()
}

/// Write `value` unless the file already holds it (EC writes aren't free).
pub fn write(path: impl AsRef<Path>, value: &str) -> io::Result<()> {
    let path = path.as_ref();
    if read(path).as_deref() == Some(value) {
        return Ok(());
    }
    fs::write(path, value)
}

pub fn ec(attr: &str) -> PathBuf {
    Path::new(EC).join(attr)
}

pub fn ec_loaded() -> bool {
    Path::new(EC).is_dir()
}

/// msi-ec lists the accepted values of a setting in `available_<name>s`.
pub fn ec_accepts(list_attr: &str, value: &str) -> bool {
    read(ec(list_attr)).is_some_and(|l| l.split_whitespace().any(|v| v == value))
}

fn power_supplies() -> impl Iterator<Item = PathBuf> {
    fs::read_dir("/sys/class/power_supply")
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
}

/// The laptop battery (not a mouse's), i.e. a "Battery" with system scope.
pub fn battery() -> Option<PathBuf> {
    power_supplies().find(|p| {
        read(p.join("type")).as_deref() == Some("Battery")
            && read(p.join("scope")).is_none_or(|s| s == "System")
    })
}

pub fn on_ac() -> bool {
    power_supplies().any(|p| {
        read(p.join("type")).as_deref() == Some("Mains") && read(p.join("online")).as_deref() == Some("1")
    })
}

/// The NVIDIA GPU's PCI device directory.
pub fn dgpu() -> Option<PathBuf> {
    fs::read_dir("/sys/bus/pci/devices").ok()?.flatten().map(|e| e.path()).find(|p| {
        read(p.join("vendor")).as_deref() == Some("0x10de")
            && read(p.join("class")).is_some_and(|c| c.starts_with("0x03"))
    })
}

pub struct Battery {
    pub percent: i64,
    pub status: String,
    /// Watts, positive while charging, negative while discharging.
    pub watts: Option<f64>,
    pub limit: Option<i64>,
}

pub fn battery_info() -> Option<Battery> {
    let b = battery()?;
    let status = read(b.join("status")).unwrap_or_default();
    let micro_w = read_num(b.join("power_now")).or_else(|| {
        let mut current = read_num(b.join("current_now"))?.abs();
        // Work around MSI EC signed 16-bit discharge current underflow
        // (e.g. -64762000 uA -> 65536 - 64762 = 774 mA).
        if current > 30_000_000 && current <= 65_536_000 {
            current = 65_536_000 - current;
        }
        Some(current * read_num(b.join("voltage_now"))? / 1_000_000)
    });
    let sign = match status.as_str() {
        "Discharging" => -1.0,
        _ => 1.0,
    };
    Some(Battery {
        percent: read_num(b.join("capacity"))?,
        watts: micro_w.map(i64::abs).filter(|&w| w != 0).map(|w| sign * w as f64 / 1e6),
        limit: read_num(b.join("charge_control_end_threshold")),
        status,
    })
}

/// Fan speeds in RPM, from msi-wmi-platform's hwmon. msi-ec's
/// `realtime_fan_speed` is wrong on this laptop's EC firmware (2631EMS1).
pub fn fan_rpms() -> Vec<i64> {
    let Some(hwmon) = fs::read_dir("/sys/class/hwmon").ok().and_then(|d| {
        d.flatten().map(|e| e.path()).find(|p| read(p.join("name")).as_deref() == Some("msi_wmi_platform"))
    }) else {
        return Vec::new();
    };
    // fan3/fan4 exist but are always 0 (no such fans on this model).
    (1..=2).filter_map(|i| read_num(hwmon.join(format!("fan{i}_input")))).collect()
}

/// "2448 / 2474 RPM", or "?" when the fans can't be read.
pub fn fans_text() -> String {
    match fan_rpms().as_slice() {
        [] => "?".into(),
        f => f.iter().map(i64::to_string).collect::<Vec<_>>().join(" / ") + " RPM",
    }
}
