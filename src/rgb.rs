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

/// 2D grid of bitmask zones across M0..M3 (4 rows x 8 cols = 32 addressable bits).
/// Each bit `i` has `(x, y)` coordinates in keyboard space (x: 0..7, y: 0..3) so
/// key presses radiate outward in a circular water-ripple pattern.
const GRID_ROWS: usize = 4;
const GRID_COLS: usize = 8;
const GRID_ZONES: usize = GRID_ROWS * GRID_COLS;

const RIPPLE_DURATION: f32 = 0.85;
const RIPPLE_SPEED: f32 = 7.5; // grid units per second
const RIPPLE_WIDTH: f32 = 0.95;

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
    Rainbow,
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
            RgbMode::Off | RgbMode::Rainbow => PRESET_COLORS[0].1,
            RgbMode::Static(c) | RgbMode::Breathe(c) | RgbMode::Ripple(c) => c,
        }
    }

    pub fn with_color(self, c: [u8; 3]) -> RgbMode {
        match self {
            RgbMode::Off | RgbMode::Rainbow | RgbMode::Static(_) => RgbMode::Static(c),
            RgbMode::Breathe(_) => RgbMode::Breathe(c),
            RgbMode::Ripple(_) => RgbMode::Ripple(c),
        }
    }

    pub fn to_file_string(self) -> String {
        match self {
            RgbMode::Off => "off".into(),
            RgbMode::Rainbow => "rainbow".into(),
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
            "rainbow" | "wave" => Some(RgbMode::Rainbow),
            "static" | "steady" => Some(RgbMode::Static(color)),
            "breathe" | "breath" => Some(RgbMode::Breathe(color)),
            "ripple" => Some(RgbMode::Ripple(color)),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            RgbMode::Off => "Off",
            RgbMode::Rainbow => "Rainbow Wave",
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

    fn set_rainbow(&self) -> io::Result<()> {
        self.select_zone(ALL_ZONES)?;
        let mut pkt = [0u8; 64];
        pkt[0] = 0x02;
        pkt[1] = 0x02;
        pkt[2] = 0x03; // hardware color wave
        let speed: u16 = 400; // 4.00s smooth rainbow cycle
        pkt[3] = (speed & 0xFF) as u8;
        pkt[4] = (speed >> 8) as u8;
        pkt[7] = 0x0F;
        pkt[8] = 0x01;
        pkt[9] = 0x01; // left-to-right wave
        let stops: &[[u8; 4]] = &[
            [0x00, 0xFF, 0x00, 0x00], // Red
            [0x11, 0xFF, 0x80, 0x00], // Orange
            [0x22, 0xFF, 0xFF, 0x00], // Yellow
            [0x33, 0x00, 0xFF, 0x00], // Green
            [0x44, 0x00, 0xFF, 0xFF], // Cyan
            [0x55, 0x00, 0x00, 0xFF], // Blue
            [0x64, 0xFF, 0x00, 0xFF], // Magenta
        ];
        for (i, stop) in stops.iter().enumerate() {
            let off = 10 + i * 4;
            pkt[off..off + 4].copy_from_slice(stop);
        }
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
                        RgbMode::Rainbow => hid.set_rainbow(),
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
    x: f32,
    y: f32,
    start: Instant,
}

fn zone_mask(idx: usize) -> [u8; 4] {
    let mut m = [0u8; 4];
    m[idx / 8] = 1u8 << (idx % 8);
    m
}

fn zone_xy(idx: usize) -> (f32, f32) {
    let row = idx / GRID_COLS;
    let col = idx % GRID_COLS;
    (col as f32, row as f32)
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
    let mut last_zones = [[0u8; 3]; GRID_ZONES];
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

        // Drain any pending key press events (only keycode -> 2D keyboard coords, never logged).
        if ready > 0 && (fds[0].revents & POLLIN) != 0 {
            let mut ev = InputEvent::default();
            let size = std::mem::size_of::<InputEvent>();
            loop {
                let n = unsafe { read(kbd_fd, (&mut ev as *mut InputEvent).cast(), size) };
                if n != size as isize {
                    break;
                }
                if ev.type_ == EV_KEY && ev.value == 1 {
                    let (x, y) = keycode_to_xy(ev.code);
                    if waves.len() >= 8 {
                        waves.remove(0);
                    }
                    waves.push(RippleWave { x, y, start: Instant::now() });
                }
            }
        }

        // Drop finished waves.
        let now = Instant::now();
        waves.retain(|w| now.duration_since(w.start) < Duration::from_secs_f32(RIPPLE_DURATION));

        // Compute 2D circular water-ripple ring intensity for each zone, updating only changed ones.
        for z in 0..GRID_ZONES {
            let (zx, zy) = zone_xy(z);
            let mut intensity: f32 = 0.0;
            for w in &waves {
                let age = now.duration_since(w.start).as_secs_f32();
                let radius = age * RIPPLE_SPEED;
                let dx = zx - w.x;
                let dy = (zy - w.y) * 1.4; // match physical aspect ratio of keyboard rows vs cols
                let dist_from_center = (dx * dx + dy * dy).sqrt();
                let ring_dist = (dist_from_center - radius).abs();
                let ring = (-(ring_dist / RIPPLE_WIDTH).powi(2)).exp();
                let fade = (1.0 - age / RIPPLE_DURATION).clamp(0.0, 1.0);
                intensity = (intensity + ring * fade).min(1.0);
            }
            let c = [
                (base_color[0] as f32 * intensity) as u8,
                (base_color[1] as f32 * intensity) as u8,
                (base_color[2] as f32 * intensity) as u8,
            ];
            if c != last_zones[z] {
                let _ = hid.set_static(zone_mask(z), c);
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

/// Map Linux evdev keycode to 2D keyboard coordinates (x: 0.0..7.0, y: 0.0..3.0).
fn keycode_to_xy(code: u16) -> (f32, f32) {
    match code {
        // Row 0: Esc, Function row, Number row
        1 | 41 => (0.0, 0.0),
        2 | 59 => (0.5, 0.0),
        3 | 60 => (1.0, 0.0),
        4 | 61 => (1.5, 0.0),
        5 | 62 => (2.0, 0.0),
        6 | 63 => (2.5, 0.0),
        7 | 64 => (3.0, 0.0),
        8 | 65 => (3.5, 0.0),
        9 | 66 => (4.0, 0.0),
        10 | 67 => (4.5, 0.0),
        11 | 68 => (5.0, 0.0),
        12 | 87 => (5.5, 0.0),
        13 | 88 => (6.0, 0.0),
        14 => (6.5, 0.0), // Backspace

        // Row 1: Tab, QWERTYUIOP, [], \
        15 => (0.2, 1.0),
        16 => (0.8, 1.0),
        17 => (1.3, 1.0),
        18 => (1.8, 1.0),
        19 => (2.3, 1.0),
        20 => (2.8, 1.0),
        21 => (3.3, 1.0),
        22 => (3.8, 1.0),
        23 => (4.3, 1.0),
        24 => (4.8, 1.0),
        25 => (5.3, 1.0),
        26 => (5.8, 1.0),
        27 => (6.2, 1.0),
        43 => (6.6, 1.0),

        // Row 2: Caps, ASDFGHJKL, ;, ', Enter
        58 => (0.2, 2.0),
        30 => (0.9, 2.0),
        31 => (1.4, 2.0),
        32 => (1.9, 2.0),
        33 => (2.4, 2.0),
        34 => (2.9, 2.0),
        35 => (3.4, 2.0),
        36 => (3.9, 2.0),
        37 => (4.4, 2.0),
        38 => (4.9, 2.0),
        39 => (5.4, 2.0),
        40 => (5.9, 2.0),
        28 => (6.5, 2.0), // Enter

        // Row 3: Shift, ZXCVBNM, Space, Modifiers, Arrows
        42 | 29 => (0.3, 3.0),
        125 | 56 => (1.0, 3.0),
        44 => (1.2, 3.0),
        45 => (1.7, 3.0),
        46 => (2.2, 3.0),
        47 => (2.7, 3.0),
        48 => (3.2, 3.0),
        57 => (3.2, 3.0), // Space
        49 => (3.7, 3.0),
        50 => (4.2, 3.0),
        51 => (4.7, 3.0),
        52 => (5.2, 3.0),
        53 => (5.7, 3.0),
        54 | 100 | 97 => (6.2, 3.0),
        // Right side / Arrows / Numpad
        103 => (6.6, 2.5), // Up
        105 | 108 | 106 => (6.6, 3.0), // Left/Down/Right
        _ => (7.0, 1.5),   // Numpad / Nav
    }
}
