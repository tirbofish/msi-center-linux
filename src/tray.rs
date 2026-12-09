//! `msi-center tray`: the system tray icon. Runs as the user.
//!
//! The tray thread (ksni) only sends commands over a channel; this thread
//! does the I/O and pushes a fresh snapshot to the tray every few seconds.

use std::process::Command;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::Duration;

use ksni::blocking::TrayMethods;
use ksni::menu::{CheckmarkItem, RadioGroup, RadioItem, StandardItem, SubMenu};
use ksni::{MenuItem, Orientation, ToolTip};
use zbus::blocking::Connection;

use crate::dbus::{self, GfxMode};
use crate::mode::{self, Mode};
use crate::rgb::{self, PRESET_COLORS, RgbMode};
use crate::sys::{self, Battery};

const REFRESH: Duration = Duration::from_secs(3);
const CHARGE_LIMITS: [(i64, &str); 3] =
    [(60, "Best for battery (60%)"), (80, "Balanced (80%)"), (100, "Best for mobility (100%)")];

enum Cmd {
    Mode(Mode),
    Step(i32),
    Gfx(GfxMode),
    Charge(i64),
    Rgb(RgbMode),
    Auto60Hz(bool),
    Webcam(bool),
    FnSwap(bool),
    Logout,
    Refresh,
}

#[derive(Default)]
struct State {
    wanted: Option<Mode>,
    applied: Option<Mode>,
    ec_loaded: bool,
    cpu_temp: Option<i64>,
    gpu_temp: Option<i64>,
    /// Fan RPMs, already formatted (see sys::fans_text).
    fans: String,
    battery: Option<Battery>,
    gfx_mode: Option<u32>,
    gfx_power: Option<u32>,
    /// (action, mode): a GPU switch waiting for logout (0) or reboot (1).
    gfx_pending: Option<(u32, u32)>,
    rgb_available: bool,
    rgb: RgbMode,
    auto_60hz: bool,
    webcam: Option<bool>,
    fn_swapped: Option<bool>,
    error: Option<String>,
}

impl State {
    fn read(conn: Option<&Connection>, auto_60hz: bool) -> State {
        let ec_num = |a: &str| sys::read_num(sys::ec(a));
        let gfx_mode = conn.and_then(|c| dbus::gfx_mode(c).ok());
        let gfx_pending = conn.and_then(|c| {
            let action = dbus::gfx_pending_action(c).ok()?;
            (action <= 1).then(|| Some((action, dbus::gfx_pending_mode(c).ok()?)))?
        });
        State {
            wanted: Some(mode::wanted()),
            applied: mode::applied(),
            ec_loaded: sys::ec_loaded(),
            cpu_temp: ec_num("cpu/realtime_temperature"),
            gpu_temp: ec_num("gpu/realtime_temperature"),
            fans: sys::fans_text(),
            battery: sys::battery_info(),
            gfx_power: gfx_mode.and(conn.and_then(|c| dbus::gfx_power(c).ok())),
            gfx_mode,
            gfx_pending,
            rgb_available: rgb::available(),
            rgb: rgb::wanted(),
            auto_60hz,
            webcam: sys::read(sys::ec("webcam")).map(|s| s == "on"),
            fn_swapped: sys::read(sys::ec("fn_key")).map(|s| s == "left"),
            error: None,
        }
    }

    /// The mode the hardware is in (what AI picked, when on AI).
    fn current(&self) -> Mode {
        self.applied.or(self.wanted).unwrap_or(Mode::Balanced)
    }

    fn mode_title(&self) -> String {
        match (self.wanted, self.applied) {
            (Some(Mode::Ai), Some(a)) => format!("AI → {}", a.label()),
            (Some(w), _) => w.label().into(),
            _ => "?".into(),
        }
    }

    fn sensors_line(&self) -> Option<String> {
        let t = |v: Option<i64>| v.map_or("?".into(), |v| format!("{v}°C"));
        self.ec_loaded.then(|| {
            format!("CPU {}  ·  GPU {}  ·  Fans {}", t(self.cpu_temp), t(self.gpu_temp), self.fans)
        })
    }

    fn battery_line(&self) -> Option<String> {
        let b = self.battery.as_ref()?;
        let power = match (b.status.as_str(), b.watts) {
            ("Discharging", Some(w)) => format!("using {:.1} W", -w),
            ("Charging", Some(w)) => format!("charging {w:.1} W"),
            ("Charging", None) => "charging".into(),
            _ => "plugged in".into(),
        };
        Some(format!("Battery {}%  ·  {power}", b.percent))
    }

    fn gfx_label(&self) -> String {
        let mode = match self.gfx_mode {
            Some(0) => "MSHybrid",
            Some(1) => "Integrated",
            Some(_) => "other",
            None => return "Graphics: Discrete / supergfxd off".into(),
        };
        match self.gfx_power {
            Some(p) => format!("Graphics: {mode} (RTX {})", dbus::power_label(p)),
            None => format!("Graphics: {mode}"),
        }
    }
}

struct Tray {
    st: State,
    tx: Sender<Cmd>,
    scroll: i32,
}

impl Tray {
    fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
    }
}

fn label(text: impl Into<String>) -> MenuItem<Tray> {
    StandardItem { label: text.into(), enabled: false, ..Default::default() }.into()
}

fn action(text: impl Into<String>, icon: &str, f: impl Fn(&mut Tray) + Send + 'static) -> MenuItem<Tray> {
    StandardItem { label: text.into(), icon_name: icon.into(), activate: Box::new(f), ..Default::default() }.into()
}

impl ksni::Tray for Tray {
    // Left click opens the menu, like Plasma's own tray icons.
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String {
        "msi-center".into()
    }

    fn category(&self) -> ksni::Category {
        ksni::Category::Hardware
    }

    fn title(&self) -> String {
        format!("MSI Center: {}", self.st.mode_title())
    }

    fn icon_name(&self) -> String {
        self.st.current().icon().into()
    }

    fn status(&self) -> ksni::Status {
        if self.st.gfx_pending.is_some() || self.st.error.is_some() {
            ksni::Status::NeedsAttention
        } else {
            ksni::Status::Active
        }
    }

    fn attention_icon_name(&self) -> String {
        "dialog-warning".into()
    }

    fn tool_tip(&self) -> ToolTip {
        let st = &self.st;
        let mut lines: Vec<String> = [st.sensors_line(), st.battery_line(), Some(st.gfx_label())]
            .into_iter()
            .flatten()
            .collect();
        if let Some(e) = &st.error {
            lines.push(format!("⚠ {e}"));
        }
        ToolTip {
            title: self.title(),
            description: lines.join("\n"),
            icon_name: self.icon_name(),
            icon_pixmap: vec![],
        }
    }

    /// Scroll over the icon: up = more performance, down = less.
    fn scroll(&mut self, delta: i32, orientation: Orientation) {
        if orientation != Orientation::Vertical {
            return;
        }
        // Plasma sends 120 per wheel notch (touchpads send many small ones).
        self.scroll += delta;
        let steps = self.scroll / 120;
        if steps != 0 {
            self.scroll -= steps * 120;
            self.send(Cmd::Step(steps.signum()));
        }
    }

    fn menu_about_to_show(&mut self) {
        self.send(Cmd::Refresh);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let st = &self.st;
        let mut m = Vec::new();

        // Status
        match st.sensors_line() {
            Some(l) => m.push(label(l)),
            None => m.push(label("⚠ msi-ec not loaded: only the power profile changes")),
        }
        if let Some(l) = st.battery_line() {
            m.push(label(l));
        }
        if let Some(e) = &st.error {
            m.push(label(format!("⚠ {e}")));
        }
        m.push(MenuItem::Separator);

        // Performance / fans
        m.push(
            RadioGroup {
                selected: st.wanted.map_or(usize::MAX, Mode::index),
                select: Box::new(|t: &mut Tray, i| t.send(Cmd::Mode(Mode::ALL[i]))),
                options: Mode::ALL
                    .iter()
                    .map(|&md| RadioItem {
                        label: match md {
                            Mode::Eco => "Eco  —  quiet, long battery".into(),
                            Mode::Apex => "Extreme (Apex)  —  Cooler Boost".into(),
                            Mode::Ai => match (st.wanted, st.applied) {
                                (Some(Mode::Ai), Some(a)) => format!("AI  —  now {}", a.label()),
                                _ => "AI  —  picks for you".into(),
                            },
                            _ => md.label().into(),
                        },
                        icon_name: md.icon().into(),
                        ..Default::default()
                    })
                    .collect(),
            }
            .into(),
        );
        m.push(MenuItem::Separator);

        // Graphics
        let mut gfx: Vec<MenuItem<Self>> = Vec::new();
        if let Some(mode) = st.gfx_mode {
            gfx.push(
                RadioGroup {
                    selected: match mode {
                        0 => 1,
                        1 => 0,
                        _ => usize::MAX,
                    },
                    select: Box::new(|t: &mut Tray, i| {
                        t.send(Cmd::Gfx(if i == 0 { GfxMode::Integrated } else { GfxMode::Hybrid }))
                    }),
                    options: vec![
                        RadioItem { label: "Integrated  —  RTX off, best battery".into(), ..Default::default() },
                        RadioItem { label: "MSHybrid  —  RTX on demand".into(), ..Default::default() },
                    ],
                }
                .into(),
            );
            if let Some((act, to)) = st.gfx_pending {
                let to = if to == 1 { "Integrated" } else { "MSHybrid" };
                if act == 0 {
                    gfx.push(label(format!("⚠ Log out to finish switching to {to}")));
                    gfx.push(action("Log out now…", "system-log-out", |t| t.send(Cmd::Logout)));
                } else {
                    gfx.push(label(format!("⚠ Reboot to finish switching to {to}")));
                }
            }
            gfx.push(MenuItem::Separator);
        }
        gfx.push(label("Discrete: set GPU mode in the BIOS,"));
        gfx.push(label("then boot the \"discrete-gpu\" entry"));
        m.push(SubMenu { label: st.gfx_label(), icon_name: "video-display".into(), submenu: gfx, ..Default::default() }.into());

        // Battery charge limit
        if let Some(limit) = st.battery.as_ref().and_then(|b| b.limit) {
            m.push(
                SubMenu {
                    label: format!("Charge limit: {limit}%"),
                    icon_name: "battery-good-charging".into(),
                    submenu: vec![
                        RadioGroup {
                            selected: CHARGE_LIMITS.iter().position(|&(v, _)| v == limit).unwrap_or(usize::MAX),
                            select: Box::new(|t: &mut Tray, i| t.send(Cmd::Charge(CHARGE_LIMITS[i].0))),
                            options: CHARGE_LIMITS
                                .iter()
                                .map(|&(_, l)| RadioItem { label: l.into(), ..Default::default() })
                                .collect(),
                        }
                        .into(),
                    ],
                    ..Default::default()
                }
                .into(),
            );
        }

        // Keyboard RGB
        if st.rgb_available {
            let cur_color = st.rgb.color();
            let mode_idx = match st.rgb {
                RgbMode::Off => 0,
                RgbMode::Rainbow => 1,
                RgbMode::Ripple(_) => 2,
                RgbMode::Static(_) => 3,
                RgbMode::Breathe(_) => 4,
            };
            let color_idx = PRESET_COLORS
                .iter()
                .position(|&(_, c)| c == cur_color)
                .unwrap_or(usize::MAX);
            let cur_rgb = st.rgb;
            let custom_label = if color_idx == usize::MAX {
                format!("Custom color… (#{:02x}{:02x}{:02x})", cur_color[0], cur_color[1], cur_color[2])
            } else {
                "Custom color…".into()
            };
            let rgb_menu: Vec<MenuItem<Self>> = vec![
                RadioGroup {
                    selected: mode_idx,
                    select: Box::new(move |t: &mut Tray, i| {
                        let next = match i {
                            0 => RgbMode::Off,
                            1 => RgbMode::Rainbow,
                            2 => RgbMode::Ripple(cur_color),
                            3 => RgbMode::Static(cur_color),
                            _ => RgbMode::Breathe(cur_color),
                        };
                        t.send(Cmd::Rgb(next));
                    }),
                    options: vec![
                        RadioItem { label: "Off".into(), ..Default::default() },
                        RadioItem { label: "Rainbow Wave  —  default".into(), ..Default::default() },
                        RadioItem { label: "Ripple  —  key press wave".into(), ..Default::default() },
                        RadioItem { label: "Static".into(), ..Default::default() },
                        RadioItem { label: "Breathe".into(), ..Default::default() },
                    ],
                }
                .into(),
                MenuItem::Separator,
                RadioGroup {
                    selected: color_idx,
                    select: Box::new(move |t: &mut Tray, i| {
                        let c = PRESET_COLORS[i].1;
                        t.send(Cmd::Rgb(cur_rgb.with_color(c)));
                    }),
                    options: PRESET_COLORS
                        .iter()
                        .map(|&(name, _)| RadioItem { label: name.into(), ..Default::default() })
                        .collect(),
                }
                .into(),
                action(custom_label, "color-management", move |t| {
                    let tx = t.tx.clone();
                    std::thread::spawn(move || {
                        let def = format!("#{:02x}{:02x}{:02x}", cur_color[0], cur_color[1], cur_color[2]);
                        if let Ok(out) = Command::new("kdialog")
                            .args(["--getcolor", "--default", &def, "--title", "MSI Center — Keyboard RGB"])
                            .output()
                        {
                            if out.status.success() {
                                let s = String::from_utf8_lossy(&out.stdout);
                                if let Some(c) = rgb::parse_hex(&s) {
                                    let _ = tx.send(Cmd::Rgb(cur_rgb.with_color(c)));
                                }
                            }
                        }
                    });
                }),
            ];
            m.push(
                SubMenu {
                    label: format!("Keyboard RGB: {}", st.rgb.label()),
                    icon_name: "input-keyboard".into(),
                    submenu: rgb_menu,
                    ..Default::default()
                }
                .into(),
            );
        }

        // Display Power Saver: auto 60 Hz on battery, max Hz on AC
        let auto60 = st.auto_60hz;
        m.push(
            CheckmarkItem {
                label: "Auto 60 Hz on battery".into(),
                icon_name: "video-display".into(),
                checked: auto60,
                activate: Box::new(move |t: &mut Tray| t.send(Cmd::Auto60Hz(!auto60))),
                ..Default::default()
            }
            .into(),
        );

        if let Some(on) = st.webcam {
            m.push(
                CheckmarkItem {
                    label: "Webcam".into(),
                    icon_name: "camera-web".into(),
                    checked: on,
                    activate: Box::new(move |t: &mut Tray| t.send(Cmd::Webcam(!on))),
                    ..Default::default()
                }
                .into(),
            );
        }

        if let Some(swapped) = st.fn_swapped {
            m.push(
                CheckmarkItem {
                    label: "Swap Fn / Win keys".into(),
                    icon_name: "preferences-desktop-keyboard".into(),
                    checked: swapped,
                    activate: Box::new(move |t: &mut Tray| t.send(Cmd::FnSwap(!swapped))),
                    ..Default::default()
                }
                .into(),
            );
        }

        m.push(MenuItem::Separator);
        m.push(action("Quit", "application-exit", |_| std::process::exit(0)));
        m
    }
}

fn execute(cmd: Cmd, st: &State, sys_bus: Option<&Connection>, auto_60hz: &mut bool) -> Result<(), String> {
    let no_daemon = |e: std::io::Error| {
        format!("can't set the mode ({e}): is msi-center's daemon running and are you in its group?")
    };
    match cmd {
        Cmd::Refresh => Ok(()),
        Cmd::Mode(m) => mode::set_wanted(m).map_err(no_daemon),
        Cmd::Step(dir) => {
            const STEPS: [Mode; 4] = [Mode::Eco, Mode::Balanced, Mode::Extreme, Mode::Apex];
            let i = STEPS.iter().position(|&m| m == st.current()).unwrap_or(1) as i32;
            let next = STEPS[(i + dir).clamp(0, STEPS.len() as i32 - 1) as usize];
            mode::set_wanted(next).map_err(no_daemon)
        }
        Cmd::Gfx(g) => {
            let c = sys_bus.ok_or("no system D-Bus")?;
            dbus::set_gfx_mode(c, g).map(drop).map_err(|e| format!("GPU switch failed: {e}"))
        }
        Cmd::Charge(v) => {
            let b = sys::battery().ok_or("no battery")?;
            sys::write(b.join("charge_control_end_threshold"), &v.to_string())
                .map_err(|e| format!("can't set the charge limit: {e}"))
        }
        Cmd::Rgb(m) => rgb::set_wanted(m).map_err(no_daemon),
        Cmd::Auto60Hz(on) => {
            *auto_60hz = on;
            save_auto_60hz(on);
            if on {
                apply_refresh_rate(sys::on_ac());
            } else {
                apply_refresh_rate(true);
            }
            Ok(())
        }
        Cmd::Webcam(on) => sys::write(sys::ec("webcam"), if on { "on" } else { "off" })
            .map_err(|e| format!("can't switch the webcam: {e}")),
        Cmd::FnSwap(swapped) => sys::write(sys::ec("fn_key"), if swapped { "left" } else { "right" })
            .map_err(|e| format!("can't swap Fn/Win: {e}")),
        Cmd::Logout => {
            let c = Connection::session().map_err(|e| e.to_string())?;
            c.call_method(Some("org.kde.LogoutPrompt"), "/LogoutPrompt", Some("org.kde.LogoutPrompt"), "promptLogout", &())
                .map(drop)
                .map_err(|e| format!("couldn't open the logout dialog: {e}"))
        }
    }
}

fn auto_60hz_path() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config")))?;
    Some(base.join("msi-center-auto60hz"))
}

fn load_auto_60hz() -> bool {
    auto_60hz_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|s| s.trim() != "0")
        .unwrap_or(true)
}

fn save_auto_60hz(on: bool) {
    if let Some(p) = auto_60hz_path() {
        let _ = std::fs::write(p, if on { "1" } else { "0" });
    }
}

/// Switch the internal panel (`eDP-1`) to ~60 Hz on battery and max Hz on AC.
fn apply_refresh_rate(on_ac: bool) {
    let Ok(out) = Command::new("kscreen-doctor").arg("-o").output() else { return };
    let text = String::from_utf8_lossy(&out.stdout);
    // Strip ANSI escape codes from kscreen-doctor output.
    let clean = strip_ansi(&text);
    let mut in_edp = false;
    let mut modes_line = None;
    for line in clean.lines() {
        if line.starts_with("Output:") {
            in_edp = line.contains("eDP-1");
        } else if in_edp && line.trim_start().starts_with("Modes:") {
            modes_line = Some(line.trim_start().trim_start_matches("Modes:").trim().to_owned());
            break;
        }
    }
    let Some(modes_line) = modes_line else { return };
    // Parse tokens like "1:2560x1600@240.00*!" and "8:2560x1600@59.99"
    let mut preferred_res: Option<String> = None;
    let mut parsed: Vec<(String, String, f32, bool)> = Vec::new();
    for tok in modes_line.split_whitespace() {
        let Some((id, rest)) = tok.split_once(':') else { continue };
        let is_current = rest.contains('*');
        let is_preferred = rest.contains('!');
        let clean_rest = rest.trim_end_matches(|c| c == '*' || c == '!');
        let Some((res, hz_str)) = clean_rest.split_once('@') else { continue };
        let Ok(hz) = hz_str.parse::<f32>() else { continue };
        if is_preferred && preferred_res.is_none() {
            preferred_res = Some(res.to_owned());
        }
        parsed.push((id.to_owned(), res.to_owned(), hz, is_current));
    }
    let Some(native_res) = preferred_res.or_else(|| parsed.first().map(|m| m.1.clone())) else { return };
    let target = if on_ac {
        parsed
            .iter()
            .filter(|m| m.1 == native_res)
            .max_by(|a, b| a.2.total_cmp(&b.2))
    } else {
        parsed
            .iter()
            .filter(|m| m.1 == native_res && m.2 <= 65.0)
            .max_by(|a, b| a.2.total_cmp(&b.2))
    };
    if let Some((id, _, _, is_current)) = target {
        if !*is_current {
            let _ = Command::new("kscreen-doctor")
                .arg(format!("output.eDP-1.mode.{id}"))
                .status();
        }
    }
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.next() == Some('[') {
                for c2 in chars.by_ref() {
                    if c2.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    // One tray only: hold a name on the session bus. A second `msi-center tray`
    // (app menu, autostart, systemd) finds it taken and exits quietly.
    let session = Connection::session()?;
    if let Err(zbus::Error::NameTaken) = session.request_name_with_flags(
        "org.msicenter.Tray",
        zbus::fdo::RequestNameFlags::DoNotQueue.into(),
    ) {
        eprintln!("msi-center tray is already running");
        return Ok(());
    }

    let sys_bus = Connection::system().ok();
    let mut auto_60hz = load_auto_60hz();
    let mut last_ac = sys::on_ac();
    if auto_60hz {
        apply_refresh_rate(last_ac);
    }

    let (tx, rx) = mpsc::channel();
    let handle = Tray { st: State::read(sys_bus.as_ref(), auto_60hz), tx, scroll: 0 }
        // Started with the session: wait for Plasma's tray instead of failing.
        .assume_sni_available(true)
        .spawn()?;

    let mut error = None;
    let mut wait = REFRESH;
    loop {
        match rx.recv_timeout(wait) {
            Ok(cmd) => {
                let st = State::read(sys_bus.as_ref(), auto_60hz);
                error = execute(cmd, &st, sys_bus.as_ref(), &mut auto_60hz).err();
                // Daemon watches via inotify and applies immediately.
                wait = Duration::from_millis(300);
            }
            Err(RecvTimeoutError::Timeout) => wait = REFRESH,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
        let ac = sys::on_ac();
        if ac != last_ac {
            last_ac = ac;
            if auto_60hz {
                apply_refresh_rate(ac);
            }
        }
        let mut st = State::read(sys_bus.as_ref(), auto_60hz);
        st.error = error.clone();
        if handle.update(|t| t.st = st).is_none() {
            return Ok(()); // tray service stopped
        }
    }
}
