//! System D-Bus services: supergfxd (GPU mode) and power-profiles-daemon.

use zbus::blocking::{Connection, Proxy};

/// supergfxd's GfxMode, sent as a u32 index.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GfxMode {
    Hybrid = 0,
    Integrated = 1,
}

/// supergfxd's GfxPower.
pub fn power_label(p: u32) -> &'static str {
    match p {
        0 => "active",
        1 => "sleeping",
        2 => "off",
        _ => "unknown",
    }
}

fn gfx(conn: &Connection) -> zbus::Result<Proxy<'static>> {
    Proxy::new(conn, "org.supergfxctl.Daemon", "/org/supergfxctl/Gfx", "org.supergfxctl.Daemon")
}

pub fn gfx_mode(conn: &Connection) -> zbus::Result<u32> {
    gfx(conn)?.call("Mode", &())
}

pub fn gfx_power(conn: &Connection) -> zbus::Result<u32> {
    gfx(conn)?.call("Power", &())
}

/// The mode a switch is waiting on (only meaningful if pending_action != 4).
pub fn gfx_pending_mode(conn: &Connection) -> zbus::Result<u32> {
    gfx(conn)?.call("PendingMode", &())
}

/// 0 = log out, 1 = reboot, 4 = nothing pending.
pub fn gfx_pending_action(conn: &Connection) -> zbus::Result<u32> {
    gfx(conn)?.call("PendingUserAction", &())
}

pub fn set_gfx_mode(conn: &Connection, mode: GfxMode) -> zbus::Result<u32> {
    gfx(conn)?.call("SetMode", &(mode as u32,))
}

fn ppd(conn: &Connection) -> zbus::Result<Proxy<'static>> {
    Proxy::new(
        conn,
        "org.freedesktop.UPower.PowerProfiles",
        "/org/freedesktop/UPower/PowerProfiles",
        "org.freedesktop.UPower.PowerProfiles",
    )
}

/// power-saver / balanced / performance
pub fn set_power_profile(conn: &Connection, profile: &str) -> zbus::Result<()> {
    ppd(conn)?.set_property("ActiveProfile", profile).map_err(Into::into)
}

pub fn power_profile(conn: &Connection) -> zbus::Result<String> {
    ppd(conn)?.get_property("ActiveProfile")
}
