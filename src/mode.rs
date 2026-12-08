//! The MSI Center "user scenarios" and where the chosen one is kept.

use std::fs;
use std::io;

/// The wanted mode. Written by the tray/CLI (group-writable), read by the daemon.
pub const MODE_FILE: &str = "/var/lib/msi-center/mode";
/// What the daemon actually applied (differs from MODE_FILE in AI mode).
pub const APPLIED_FILE: &str = "/run/msi-center/applied";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Eco,
    Balanced,
    Extreme,
    /// Extreme + Cooler Boost (fans at full speed).
    Apex,
    /// Picks one of the others automatically (see daemon.rs).
    Ai,
}

impl Mode {
    pub const ALL: [Mode; 5] = [Mode::Eco, Mode::Balanced, Mode::Extreme, Mode::Apex, Mode::Ai];

    pub fn name(self) -> &'static str {
        match self {
            Mode::Eco => "eco",
            Mode::Balanced => "balanced",
            Mode::Extreme => "extreme",
            Mode::Apex => "apex",
            Mode::Ai => "ai",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Mode::Eco => "Eco",
            Mode::Balanced => "Balanced",
            Mode::Extreme => "Extreme Performance",
            Mode::Apex => "Extreme (Apex)",
            Mode::Ai => "AI",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Mode::Eco => "battery-profile-powersave",
            Mode::Balanced | Mode::Ai => "battery-profile-balanced",
            Mode::Extreme => "battery-profile-performance",
            Mode::Apex => "temperature-warm",
        }
    }

    pub fn parse(s: &str) -> Option<Mode> {
        Mode::ALL.into_iter().find(|m| m.name() == s.trim())
    }

    pub fn index(self) -> usize {
        Mode::ALL.iter().position(|&m| m == self).unwrap()
    }
}

pub fn wanted() -> Mode {
    fs::read_to_string(MODE_FILE).ok().and_then(|s| Mode::parse(&s)).unwrap_or(Mode::Balanced)
}

pub fn set_wanted(m: Mode) -> io::Result<()> {
    fs::write(MODE_FILE, m.name())
}

pub fn applied() -> Option<Mode> {
    Mode::parse(&fs::read_to_string(APPLIED_FILE).ok()?)
}
