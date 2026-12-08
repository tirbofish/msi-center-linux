//! msi-center: a lightweight MSI Center for Linux.
//!
//!   msi-center                 status
//!   msi-center <mode>          eco | balanced | extreme | apex | ai
//!   msi-center charge <pct>    battery charge limit
//!   msi-center tray            tray icon (run as the user)
//!   msi-center daemon          applies modes, runs AI mode (run as root)

mod daemon;
mod dbus;
mod mode;
mod sys;
mod tray;

use mode::Mode;

const USAGE: &str = "usage: msi-center [eco|balanced|extreme|apex|ai | charge <percent> | tray | daemon]";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let result: Result<(), Box<dyn std::error::Error>> = match args.as_slice() {
        [] | ["status"] => {
            status();
            Ok(())
        }
        ["tray"] => tray::run(),
        ["daemon"] => daemon::run().map_err(Into::into),
        ["charge", pct] => charge(pct),
        [m] if Mode::parse(m).is_some() => mode::set_wanted(Mode::parse(m).unwrap())
            .map(|_| println!("mode: {m}"))
            .map_err(|e| format!("can't write {}: {e} (is the daemon running, are you in its group?)", mode::MODE_FILE).into()),
        ["-h" | "--help" | "help"] => {
            println!("{USAGE}");
            Ok(())
        }
        _ => Err(USAGE.into()),
    };
    if let Err(e) = result {
        eprintln!("msi-center: {e}");
        std::process::exit(1);
    }
}

fn charge(pct: &str) -> Result<(), Box<dyn std::error::Error>> {
    let v: u8 = pct.trim_end_matches('%').parse().map_err(|_| "charge limit must be a number")?;
    if !(10..=100).contains(&v) {
        return Err("charge limit must be 10-100".into());
    }
    let b = sys::battery().ok_or("no battery found")?;
    sys::write(b.join("charge_control_end_threshold"), &v.to_string())
        .map_err(|e| format!("can't set charge limit: {e} (msi-ec loaded? daemon running?)"))?;
    println!("charge limit: {v}%");
    Ok(())
}

fn status() {
    let opt = |v: Option<String>| v.unwrap_or_else(|| "?".into());
    let wanted = mode::wanted();
    match (wanted, mode::applied()) {
        (Mode::Ai, Some(a)) => println!("mode:          ai (now {})", a.name()),
        (w, _) => println!("mode:          {}", w.name()),
    }
    if sys::ec_loaded() {
        let ec = |a: &str| opt(sys::read(sys::ec(a)));
        println!("  shift mode:  {}", ec("shift_mode"));
        println!("  fan mode:    {}", ec("fan_mode"));
        println!("  cooler boost {}", ec("cooler_boost"));
        println!("  cpu:         {}°C, fan {}%", ec("cpu/realtime_temperature"), ec("cpu/realtime_fan_speed"));
        println!("  gpu:         {}°C, fan {}%", ec("gpu/realtime_temperature"), ec("gpu/realtime_fan_speed"));
        println!("  EC firmware: {}", ec("fw_version"));
    } else {
        println!("  msi-ec isn't loaded (check: journalctl -k | grep msi_ec)");
    }
    if let Some(b) = sys::battery_info() {
        let w = b.watts.map_or(String::new(), |w| format!(", {w:+.1} W"));
        let limit = b.limit.map_or("? (needs msi-ec)".into(), |l| format!("{l}%"));
        println!("battery:       {}% {}{w}, charge limit {limit}", b.percent, b.status.to_lowercase());
    }
    if let Ok(c) = zbus::blocking::Connection::system() {
        println!("power profile: {}", opt(dbus::power_profile(&c).ok()));
        match dbus::gfx_mode(&c) {
            Ok(m) => println!(
                "gpu mode:      {} (RTX {})",
                match m {
                    0 => "MSHybrid",
                    1 => "Integrated",
                    _ => "other",
                },
                dbus::gfx_power(&c).map_or("?", dbus::power_label)
            ),
            Err(_) => println!("gpu mode:      supergfxd not running (Discrete boot?)"),
        }
    }
}
