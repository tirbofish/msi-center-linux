//! `msi-center tray`: the system tray icon. Runs as the user.
//!
//! The tray thread (ksni) only sends commands over a channel; this thread
//! does the I/O and pushes a fresh snapshot to the tray every few seconds.

use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::Duration;

use ksni::blocking::TrayMethods;
use ksni::menu::{CheckmarkItem, RadioGroup, RadioItem, StandardItem, SubMenu};
use ksni::{MenuItem, Orientation, ToolTip};
use zbus::blocking::Connection;

use crate::dbus::{self, GfxMode};
use crate::mode::{self, Mode};
use crate::sys::{self, Battery};

const REFRESH: Duration = Duration::from_secs(3);
const CHARGE_LIMITS: [(i64, &str); 3] =
    [(60, "Best for battery (60%)"), (80, "Balanced (80%)"), (100, "Best for mobility (100%)")];

enum Cmd {
    Mode(Mode),
    Step(i32),
    Gfx(GfxMode),
    Charge(i64),
    Webcam(bool),
    Logout,
    OpenMcc,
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
    webcam: Option<bool>,
    has_mcc: bool,
    error: Option<String>,
}

impl State {
    fn read(conn: Option<&Connection>) -> State {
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
            webcam: sys::read(sys::ec("webcam")).map(|s| s == "on"),
            has_mcc: in_path("mcontrolcenter"),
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

        m.push(MenuItem::Separator);
        if st.has_mcc {
            m.push(action("Fan curves, keyboard… (MControlCenter)", "configure", |t| t.send(Cmd::OpenMcc)));
        }
        m.push(action("Quit", "application-exit", |_| std::process::exit(0)));
        m
    }
}

fn execute(cmd: Cmd, st: &State, sys_bus: Option<&Connection>) -> Result<(), String> {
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
        Cmd::Webcam(on) => sys::write(sys::ec("webcam"), if on { "on" } else { "off" })
            .map_err(|e| format!("can't switch the webcam: {e}")),
        Cmd::Logout => {
            let c = Connection::session().map_err(|e| e.to_string())?;
            c.call_method(Some("org.kde.LogoutPrompt"), "/LogoutPrompt", Some("org.kde.LogoutPrompt"), "promptLogout", &())
                .map(drop)
                .map_err(|e| format!("couldn't open the logout dialog: {e}"))
        }
        Cmd::OpenMcc => {
            let mut child = std::process::Command::new("mcontrolcenter").spawn().map_err(|e| e.to_string())?;
            std::thread::spawn(move || child.wait());
            Ok(())
        }
    }
}

fn in_path(bin: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(bin).is_file()))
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
    let (tx, rx) = mpsc::channel();
    let handle = Tray { st: State::read(sys_bus.as_ref()), tx, scroll: 0 }
        // Started with the session: wait for Plasma's tray instead of failing.
        .assume_sni_available(true)
        .spawn()?;

    let mut error = None;
    let mut wait = REFRESH;
    loop {
        match rx.recv_timeout(wait) {
            Ok(cmd) => {
                let st = State::read(sys_bus.as_ref());
                error = execute(cmd, &st, sys_bus.as_ref()).err();
                // The daemon applies modes within ~2 s: look again soon after.
                wait = Duration::from_millis(2500);
            }
            Err(RecvTimeoutError::Timeout) => wait = REFRESH,
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
        let mut st = State::read(sys_bus.as_ref());
        st.error = error.clone();
        if handle.update(|t| t.st = st).is_none() {
            return Ok(()); // tray service stopped
        }
    }
}
