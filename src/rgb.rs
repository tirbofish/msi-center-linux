//! MSI MysticLight USB HID keyboard RGB driver (e.g. 0db0:1604 MS-1604)
//! with a battery-friendly key-press Ripple engine.
//!
//! Uses 64-byte volatile HID feature reports (Report ID 2) via HIDIOCSFEATURE
//! so animations never wear flash memory.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub const RGB_FILE: &str = "/var/lib/msi-center/rgb";

/// Linux x86_64 `_IOWR('H', 0x06, 64)` = HIDIOCSFEATURE(64).
const HIDIOCSFEATURE_64: u64 = 0xC040_4806;

const ALL_ZONES: [u8; 4] = [0xFF, 0xFF, 0xFF, 0xFF];
const ZONES: [[u8; 4]; 4] = [
    [0xFF, 0x00, 0x00, 0x00],
    [0x00, 0xFF, 0x00, 0x00],
    [0x00, 0x00, 0xFF, 0x00],
    [0x00, 0x00, 0x00, 0xFF],
];

const RIPPLE_DURATION: f32 = 0.70;
const RIPPLE_SPEED: f32 = 5.5; // zones per second
const RIPPLE_WIDTH: f32 = 0.80;

pub const PRESET_COLORS: [(&str, [u8; 3]); 6] = [
    ("Cyan", [0x00, 0xC8, 0xFF]),
    ("White", [0xFF, 0xFF, 0xFF]),
    ("Red", [0xFF, 0x20, 0x40]),
    ("Green", [0x00, 0xFF, 0x70]),
    ("Purple", [0xB0, 0x40, 0xFF]),
    ("Amber", [0xFF, 0x88, 0x00]),
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RgbMode {
    Off,
    Static([u8; 3]),
    Breathe([u8; 3]),
    Ripple([u8; 3]),
}

impl Default for RgbMode {
    fn default() -> Self {
        RgbMode::Off
    }
}

impl RgbMode {
    pub fn color(self) -> [u8; 3] {
        match self {
            RgbMode::Off => PRESET_COLORS[0].1,
            RgbMode::Static(c) | RgbMode::Breathe(c) | RgbMode::Ripple(c) => c,
        }
    }

    pub fn with_color(self, c: [u8; 3]) -> RgbMode {
        match self {
            RgbMode::Off | RgbMode::Static(_) => RgbMode::Static(c),
            RgbMode::Breathe(_) => RgbMode::Breathe(c),
            RgbMode::Ripple(_) => RgbMode::Ripple(c),
        }
    }

    pub fn to_file_string(self) -> String {
        match self {
            RgbMode::Off => "off".into(),
            RgbMode::Static([r, g, b]) => format!("static {r:02x}{g:02x}{b:02x}"),
            RgbMode::Breathe([r, g, b]) => format!("breathe {r:02x}{g:02x}{b:02x}"),
            RgbMode::Ripple([r, g, b]) => format!("ripple {r:02x}{g:02x}{b:02x}"),
        }
    }

    pub fn parse(s: &str) -> Option<RgbMode> {
        let mut parts = s.split_whitespace();
        let kind = parts.next()?.to_ascii_lowercase();
        let color = parts.next().and_then(parse_hex).unwrap_or(PRESET_COLORS[0].1);
        match kind.as_str() {
            "off" => Some(RgbMode::Off),
            "static" | "steady" => Some(RgbMode::Static(color)),
            "breathe" | "breath" => Some(RgbMode::Breathe(color)),
            "ripple" => Some(RgbMode::Ripple(color)),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RgbMode::Off => "Off",
            RgbMode::Static(_) => "Static",
            RgbMode::Breathe(_) => "Breathe",
            RgbMode::Ripple(_) => "Ripple",
        }
    }
}

pub fn parse_hex(s: &str) -> Option<[u8; 3]> {
    let s = s.trim().trim_start_matches('#');
    if s.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&s[0..2], 16).ok()?;
    let g = u8::from_str_radix(&s[2..4], 16).ok()?;
    let b = u8::from_str_radix(&s[4..6], 16).ok()?;
    Some([r, g, b])
}

pub fn wanted() -> RgbMode {
    fs::read_to_string(RGB_FILE)
        .ok()
        .and_then(|s| RgbMode::parse(&s))
        .unwrap_or(RgbMode::Off)
}

pub fn set_wanted(m: RgbMode) -> io::Result<()> {
    fs::write(RGB_FILE, m.to_file_string())
}

/// Find the MSI MysticLight `/dev/hidraw*` device.
pub fn find_hidraw() -> Option<PathBuf> {
    let dir = fs::read_dir("/sys/class/hidraw").ok()?;
    for entry in dir.flatten() {
        let uevent = fs::read_to_string(entry.path().join("device/uevent")).unwrap_or_default();
        let is_msi = uevent.contains("00000DB0") || uevent.contains("00001462");
        let is_mystic = uevent.contains("MysticLight") || uevent.contains("MYSTIC");
        if is_msi && is_mystic {
            return Some(PathBuf::from("/dev").join(entry.file_name()));
        }
    }
    None
}

pub fn available() -> bool {
    find_hidraw().is_some()
}

// ---------------------------------------------------------------------------
// Raw Linux syscalls (zero external crates)

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct InputEvent {
    tv_sec: i64,
    tv_usec: i64,
    type_: u16,
    code: u16,
    value: i32,
}

const POLLIN: i16 = 0x0001;
const O_NONBLOCK: i32 = 0x800;
const EV_KEY: u16 = 1;

unsafe extern "C" {
    fn ioctl(fd: i32, request: u64, ...) -> i32;
    fn poll(fds: *mut PollFd, nfds: u64, timeout: i32) -> i32;
    fn read(fd: i32, buf: *mut std::ffi::c_void, count: usize) -> isize;
    fn pipe2(fds: *mut i32, flags: i32) -> i32;
    fn write(fd: i32, buf: *const std::ffi::c_void, count: usize) -> isize;
    fn close(fd: i32) -> i32;
}

struct HidDevice {
    file: File,
}

impl HidDevice {
    fn open() -> io::Result<Self> {
        let path = find_hidraw().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "MysticLight HID not found"))?;
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        Ok(Self { file })
    }

    fn send_feature(&self, buf: &mut [u8; 64]) -> io::Result<()> {
        let ret = unsafe { ioctl(self.file.as_raw_fd(), HIDIOCSFEATURE_64, buf.as_mut_ptr()) };
        if ret < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn select_zone(&self, mask: [u8; 4]) -> io::Result<()> {
        let mut pkt = [0u8; 64];
        pkt[0] = 0x02; // volatile feature report
        pkt[1] = 0x01; // zone select
        pkt[2..6].copy_from_slice(&mask);
        self.send_feature(&mut pkt)
    }

    fn set_off(&self) -> io::Result<()> {
        self.select_zone(ALL_ZONES)?;
        let mut pkt = [0u8; 64];
        pkt[0] = 0x02;
        pkt[1] = 0x02;
        pkt[2] = 0x00; // off
        pkt[7] = 0x0F;
        pkt[8] = 0x01;
        self.send_feature(&mut pkt)
    }

    fn set_static(&self, mask: [u8; 4], [r, g, b]: [u8; 3]) -> io::Result<()> {
        self.select_zone(mask)?;
        let mut pkt = [0u8; 64];
        pkt[0] = 0x02;
        pkt[1] = 0x02;
        pkt[2] = 0x01; // steady/static
        pkt[7] = 0x0F;
        pkt[8] = 0x01;
        pkt[9] = 0x01;
        pkt[10] = 0x00;
        pkt[11] = r;
        pkt[12] = g;
        pkt[13] = b;
        self.send_feature(&mut pkt)
    }

    fn set_breathe(&self, [r, g, b]: [u8; 3]) -> io::Result<()> {
        self.select_zone(ALL_ZONES)?;
        let mut pkt = [0u8; 64];
        pkt[0] = 0x02;
        pkt[1] = 0x02;
        pkt[2] = 0x02; // breathe
        let speed: u16 = 300; // 3.00s cycle
        pkt[3] = (speed & 0xFF) as u8;
        pkt[4] = (speed >> 8) as u8;
        pkt[7] = 0x0F;
        pkt[8] = 0x01;
        pkt[9] = 0x01;
        // Keyframe 0: full color, Keyframe 1: off, Keyframe 2: full color
        pkt[10..14].copy_from_slice(&[0x00, r, g, b]);
        pkt[14..18].copy_from_slice(&[0x32, 0, 0, 0]);
        pkt[18..22].copy_from_slice(&[0x64, r, g, b]);
        self.send_feature(&mut pkt)
    }
}

// ---------------------------------------------------------------------------
// Daemon-side RGB + Ripple controller thread

pub struct RgbController {
    shared: Arc<(Mutex<RgbMode>, Condvar)>,
    wake_tx: RawFd,
}

impl RgbController {
    pub fn spawn(initial: RgbMode) -> Self {
        let mut fds = [0i32; 2];
        unsafe { pipe2(fds.as_mut_ptr(), O_NONBLOCK) };
        let (wake_rx, wake_tx) = (fds[0], fds[1]);
        let shared = Arc::new((Mutex::new(initial), Condvar::new()));
        let bg = Arc::clone(&shared);
        std::thread::spawn(move || run_worker(bg, wake_rx));
        Self { shared, wake_tx }
    }

    pub fn set(&self, mode: RgbMode) {
        let (lock, cvar) = &*self.shared;
        {
            let mut guard = lock.lock().unwrap();
            if *guard == mode {
                return;
            }
            *guard = mode;
        }
        cvar.notify_all();
        let b = [1u8];
        unsafe {
            write(self.wake_tx, b.as_ptr().cast(), 1);
        }
    }

    /// Force re-application (e.g. after suspend/resume).
    pub fn reapply(&self) {
        let (_, cvar) = &*self.shared;
        cvar.notify_all();
        let b = [1u8];
        unsafe {
            write(self.wake_tx, b.as_ptr().cast(), 1);
        }
    }
}

impl Drop for RgbController {
    fn drop(&mut self) {
        unsafe { close(self.wake_tx) };
    }
}

fn drain_pipe(fd: RawFd) {
    let mut buf = [0u8; 32];
    while unsafe { read(fd, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
}

fn run_worker(shared: Arc<(Mutex<RgbMode>, Condvar)>, wake_rx: RawFd) {
    loop {
        let mode = *shared.0.lock().unwrap();
        drain_pipe(wake_rx);

        match mode {
            RgbMode::Ripple(color) => {
                run_ripple_loop(&shared, wake_rx, color);
            }
            other => {
                if let Ok(hid) = HidDevice::open() {
                    let res = match other {
                        RgbMode::Off => hid.set_off(),
                        RgbMode::Static(c) => hid.set_static(ALL_ZONES, c),
                        RgbMode::Breathe(c) => hid.set_breathe(c),
                        RgbMode::Ripple(_) => Ok(()),
                    };
                    if let Err(e) = res {
                        eprintln!("msi-center: RGB update failed: {e}");
                    }
                }
                // Sleep with 0 wakeups until mode changes or resume triggers reapply().
                let mut pfd = PollFd { fd: wake_rx, events: POLLIN, revents: 0 };
                unsafe { poll(&mut pfd, 1, -1) };
            }
        }
    }
}

struct RippleWave {
    origin: f32,
    start: Instant,
}

fn run_ripple_loop(shared: &Arc<(Mutex<RgbMode>, Condvar)>, wake_rx: RawFd, base_color: [u8; 3]) {
    let Ok(hid) = HidDevice::open() else {
        let mut pfd = PollFd { fd: wake_rx, events: POLLIN, revents: 0 };
        unsafe { poll(&mut pfd, 1, 2000) };
        return;
    };
    let Some(kbd_path) = find_keyboard_event() else {
        eprintln!("msi-center: no internal keyboard input device found for ripple");
        let _ = hid.set_static(ALL_ZONES, base_color);
        let mut pfd = PollFd { fd: wake_rx, events: POLLIN, revents: 0 };
        unsafe { poll(&mut pfd, 1, -1) };
        return;
    };
    let Ok(kbd) = open_nonblock(&kbd_path) else {
        eprintln!("msi-center: couldn't open {} for ripple", kbd_path.display());
        let mut pfd = PollFd { fd: wake_rx, events: POLLIN, revents: 0 };
        unsafe { poll(&mut pfd, 1, 2000) };
        return;
    };

    // Start dark so idle keyboard draws zero LED power until you type.
    let _ = hid.set_static(ALL_ZONES, [0, 0, 0]);
    let mut last_zones = [[0u8; 3]; 4];
    let mut waves: Vec<RippleWave> = Vec::new();
    let kbd_fd = kbd.as_raw_fd();

    loop {
        if *shared.0.lock().unwrap() != RgbMode::Ripple(base_color) {
            return;
        }

        // Block indefinitely when idle (0% CPU, 0 wakeups); animate at ~30 FPS while ripples exist.
        let timeout_ms = if waves.is_empty() { -1 } else { 33 };
        let mut fds = [
            PollFd { fd: kbd_fd, events: POLLIN, revents: 0 },
            PollFd { fd: wake_rx, events: POLLIN, revents: 0 },
        ];
        let ready = unsafe { poll(fds.as_mut_ptr(), 2, timeout_ms) };
        if ready > 0 && (fds[1].revents & POLLIN) != 0 {
            drain_pipe(wake_rx);
            if *shared.0.lock().unwrap() != RgbMode::Ripple(base_color) {
                return;
            }
        }

        // Drain any pending key press events (only keycode -> zone index, never logged).
        if ready > 0 && (fds[0].revents & POLLIN) != 0 {
            let mut ev = InputEvent::default();
            let size = std::mem::size_of::<InputEvent>();
            loop {
                let n = unsafe { read(kbd_fd, (&mut ev as *mut InputEvent).cast(), size) };
                if n != size as isize {
                    break;
                }
                if ev.type_ == EV_KEY && ev.value == 1 {
                    let zone = keycode_to_zone(ev.code) as f32;
                    if waves.len() >= 8 {
                        waves.remove(0);
                    }
                    waves.push(RippleWave { origin: zone, start: Instant::now() });
                }
            }
        }

        // Drop finished waves.
        let now = Instant::now();
        waves.retain(|w| now.duration_since(w.start) < Duration::from_secs_f32(RIPPLE_DURATION));

        // Compute zone colors and push only changed zones.
        for (z, mask) in ZONES.iter().enumerate() {
            let mut intensity: f32 = 0.0;
            for w in &waves {
                let age = now.duration_since(w.start).as_secs_f32();
                let radius = age * RIPPLE_SPEED;
                let dist = ((z as f32 - w.origin).abs() - radius).abs();
                let ring = (-(dist / RIPPLE_WIDTH).powi(2)).exp();
                let fade = (1.0 - age / RIPPLE_DURATION).clamp(0.0, 1.0);
                intensity = (intensity + ring * fade).min(1.0);
            }
            let c = [
                (base_color[0] as f32 * intensity) as u8,
                (base_color[1] as f32 * intensity) as u8,
                (base_color[2] as f32 * intensity) as u8,
            ];
            if c != last_zones[z] {
                let _ = hid.set_static(*mask, c);
                last_zones[z] = c;
            }
        }
    }
}

fn open_nonblock(path: &PathBuf) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new().read(true).custom_flags(O_NONBLOCK).open(path)
}

fn find_keyboard_event() -> Option<PathBuf> {
    let entries = fs::read_dir("/sys/class/input").ok()?;
    let mut fallback = None;
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(fname) = name.to_str() else { continue };
        if !fname.starts_with("event") {
            continue;
        }
        let dev_name = fs::read_to_string(e.path().join("device/name")).unwrap_or_default();
        let dev_name = dev_name.trim();
        let dev_path = PathBuf::from("/dev/input").join(fname);
        if dev_name == "AT Translated Set 2 keyboard" {
            return Some(dev_path);
        }
        let lower = dev_name.to_ascii_lowercase();
        if fallback.is_none() && lower.contains("keyboard") && !lower.contains("mouse") {
            fallback = Some(dev_path);
        }
    }
    fallback
}

/// Map Linux evdev keycode to horizontal keyboard zone 0 (left) .. 3 (right).
fn keycode_to_zone(code: u16) -> usize {
    match code {
        // Zone 0: Left (Esc, 1-4, Tab, Q-E, Caps, A-D, LShift, Z-C, LCtrl, Meta, LAlt, F1-F3)
        1 | 2..=5 | 15..=18 | 29 | 30..=32 | 41 | 42 | 44..=46 | 56 | 58 | 59..=61 | 125 => 0,
        // Zone 1: Mid-Left (5-7, R-Y, F-H, V-N, Space, F4-F7)
        6..=8 | 19..=21 | 33..=35 | 47..=49 | 57 | 62..=65 => 1,
        // Zone 2: Mid-Right (8-0, -, =, U-P, [, ], J-L, ;, ', M, ,, ., /, RAlt, RCtrl, F8-F11)
        9..=13 | 22..=27 | 36..=40 | 50..=53 | 66..=68 | 87 | 97 | 100 | 126 | 127 => 2,
        // Zone 3: Right (Backspace, \, Enter, RShift, F12, Nav, Arrows, Numpad)
        _ => 3,
    }
}
