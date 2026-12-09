//! `msi-center daemon`: runs as root. Applies the wanted mode to the EC and
//! power-profiles-daemon, runs AI mode, and lets the admin group change the
//! few settings the tray writes directly.

use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::fs::{PermissionsExt, chown};
use std::path::Path;
use std::thread::sleep;
use std::time::{Duration, Instant};

use crate::mode::{self, APPLIED_FILE, MODE_FILE, Mode};
use crate::rgb::{self, RGB_FILE, RgbController};
use crate::{dbus, sys};

const TICK_MS: i32 = 2000;
const TICK: Duration = Duration::from_secs(2);
/// AI mode stays on Extreme this long after the last sign of load.
const AI_HOLD: Duration = Duration::from_secs(30);
/// CPU use (all cores) that counts as "busy" for AI mode.
const AI_CPU_BUSY: f64 = 0.35;
/// How often AI mode looks for programs using the NVIDIA GPU.
const AI_GPU_SCAN: Duration = Duration::from_secs(10);
/// These keep the NVIDIA GPU open all the time; they don't mean it's in use.
const GPU_IGNORE: &[&str] = &[
    "kwin_wayland", "Xwayland", "plasmashell", "nvidia-powerd", "supergfxd", "nvtop",
    "nvidia-smi", "msi-center",
];

/// Attributes the tray writes directly (made writable by the admin group).
const GROUP_WRITABLE_EC: &[&str] = &["webcam", "webcam_block", "fn_key", "win_key"];
const GROUP_WRITABLE_BAT: &[&str] = &["charge_control_end_threshold", "charge_control_start_threshold"];

pub fn run() -> io::Result<()> {
    let group = std::env::var("MSI_CENTER_GROUP").unwrap_or_else(|_| "wheel".into());
    let gid = gid_of(&group);
    if gid.is_none() {
        eprintln!("msi-center: group {group} not found, only root can change settings");
    }
    setup_files(gid)?;
    let conn = zbus::blocking::Connection::system()
        .inspect_err(|e| eprintln!("msi-center: no system D-Bus ({e}), not setting power profiles"))
        .ok();

    let rgb_ctrl = RgbController::spawn(rgb::wanted());
    let state_dir = Path::new(MODE_FILE).parent().unwrap();
    let watcher = DirWatcher::new(state_dir);

    let mut ai = Ai::new();
    let mut applied: Option<Mode> = None;
    let mut suspended_offset = suspended_time();
    let mut ec_was_loaded = false;

    loop {
        // After a resume, or when msi-ec appears, the EC may not be in our mode.
        let offset = suspended_time();
        let resumed = offset > suspended_offset + 3.0;
        suspended_offset = offset;
        let ec_loaded = sys::ec_loaded();
        if resumed || (ec_loaded && !ec_was_loaded) {
            if ec_loaded {
                fix_permissions(gid);
            }
            applied = None;
            rgb_ctrl.reapply();
        }
        ec_was_loaded = ec_loaded;

        rgb_ctrl.set(rgb::wanted());

        let target = match mode::wanted() {
            Mode::Ai => ai.pick(),
            m => m,
        };
        if applied != Some(target) {
            apply(target, conn.as_ref());
            let _ = fs::write(APPLIED_FILE, target.name());
            applied = Some(target);
        }

        // Sleep until a config file changes (instant) or TICK_MS elapses.
        match &watcher {
            Some(w) => w.wait(TICK_MS),
            None => sleep(TICK),
        }
    }
}

fn apply(m: Mode, conn: Option<&zbus::blocking::Connection>) {
    // 7-point fan curves (EC 0x72..0x78 CPU, 0x8A..0x90 GPU) for <60, 60, 65, 70, 76, 80, 85°C.
    // Point 0 is the immediate baseline below 60°C so switching modes gives instant fan response.
    let (shift, fan, boost, profile, curves) = match m {
        Mode::Eco => ("eco", "silent", "off", "power-saver", None),
        Mode::Balanced | Mode::Ai => (
            "comfort",
            "advanced",
            "off",
            "balanced",
            Some(("25 40 50 60 70 80 95", "25 45 55 65 75 85 95")),
        ),
        Mode::Extreme => (
            "turbo",
            "advanced",
            "off",
            "performance",
            Some(("50 60 70 80 90 95 100", "50 65 75 85 90 95 100")),
        ),
        Mode::Apex => ("turbo", "auto", "on", "performance", None),
    };
    if sys::ec_loaded() {
        let set = |attr: &str, value: &str| {
            if let Err(e) = sys::write(sys::ec(attr), value) {
                eprintln!("msi-center: couldn't set {attr}={value}: {e}");
            }
        };
        if sys::ec("super_battery").exists() {
            set("super_battery", "off");
        }
        // Older EC layouts call turbo "sport".
        let shift = if !sys::ec_accepts("available_shift_modes", shift) && shift == "turbo" { "sport" } else { shift };
        if sys::ec_accepts("available_shift_modes", shift) {
            set("shift_mode", shift);
        }
        let has_curves = sys::ec("cpu/fan_curve").exists() && sys::ec("gpu/fan_curve").exists();
        if let (true, Some((cpu_curve, gpu_curve))) = (has_curves, curves) {
            set("cpu/fan_curve", cpu_curve);
            set("gpu/fan_curve", gpu_curve);
        }
        let fan = if fan == "advanced" && !has_curves { "auto" } else { fan };
        if sys::ec_accepts("available_fan_modes", fan) {
            set("fan_mode", fan);
        }
        if sys::ec("cooler_boost").exists() {
            set("cooler_boost", boost);
        }
    } else {
        eprintln!("msi-center: msi-ec isn't loaded, only setting the power profile");
    }
    if let Some(c) = conn {
        if let Err(e) = dbus::set_power_profile(c, profile) {
            eprintln!("msi-center: couldn't set power profile {profile}: {e}");
        }
    }
    println!("msi-center: applied {}", m.name());
}

/// Seconds spent suspended since boot: CLOCK_BOOTTIME (/proc/uptime) keeps
/// counting in suspend, Instant (CLOCK_MONOTONIC) doesn't.
fn suspended_time() -> f64 {
    static START: std::sync::OnceLock<(Instant, f64)> = std::sync::OnceLock::new();
    let uptime = || -> f64 {
        sys::read("/proc/uptime")
            .and_then(|s| s.split_whitespace().next()?.parse().ok())
            .unwrap_or(0.0)
    };
    let (start, start_uptime) = *START.get_or_init(|| (Instant::now(), uptime()));
    (uptime() - start_uptime) - start.elapsed().as_secs_f64()
}

// ---------------------------------------------------------------------------
// AI mode: battery -> Eco; plugged in -> Extreme while the CPU is busy or a
// program is using the NVIDIA GPU (and AI_HOLD after), otherwise Balanced.

struct Ai {
    last_cpu: Option<(u64, u64)>,
    last_busy: Option<Instant>,
    last_gpu_scan: Option<Instant>,
    gpu_in_use: bool,
    dgpu: Option<std::path::PathBuf>,
}

impl Ai {
    fn new() -> Self {
        Ai { last_cpu: None, last_busy: None, last_gpu_scan: None, gpu_in_use: false, dgpu: sys::dgpu() }
    }

    fn pick(&mut self) -> Mode {
        let cpu = self.cpu_busy();
        if !sys::on_ac() {
            return Mode::Eco;
        }
        if cpu >= AI_CPU_BUSY || self.gpu_busy() {
            self.last_busy = Some(Instant::now());
        }
        match self.last_busy {
            Some(t) if t.elapsed() < AI_HOLD => Mode::Extreme,
            _ => Mode::Balanced,
        }
    }

    /// Share of CPU time not idle since the last call.
    fn cpu_busy(&mut self) -> f64 {
        let Some(line) = sys::read("/proc/stat").and_then(|s| s.lines().next().map(str::to_owned)) else {
            return 0.0;
        };
        let v: Vec<u64> = line.split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
        let total: u64 = v.iter().take(8).sum();
        let idle = v.get(3).copied().unwrap_or(0) + v.get(4).copied().unwrap_or(0);
        let busy = match self.last_cpu {
            Some((t0, i0)) if total > t0 => 1.0 - (idle - i0) as f64 / (total - t0) as f64,
            _ => 0.0,
        };
        self.last_cpu = Some((total, idle));
        busy
    }

    fn gpu_busy(&mut self) -> bool {
        // Powered down = certainly unused; no need to look at processes.
        let active = self
            .dgpu
            .as_ref()
            .and_then(|d| sys::read(d.join("power/runtime_status")))
            .is_some_and(|s| s == "active");
        if !active {
            self.gpu_in_use = false;
            return false;
        }
        if self.last_gpu_scan.is_none_or(|t| t.elapsed() >= AI_GPU_SCAN) {
            self.last_gpu_scan = Some(Instant::now());
            self.gpu_in_use = gpu_users() > 0;
        }
        self.gpu_in_use
    }
}

/// Programs (other than the desktop's own) with the NVIDIA GPU open.
fn gpu_users() -> usize {
    let Ok(procs) = fs::read_dir("/proc") else { return 0 };
    procs
        .flatten()
        .filter(|p| p.file_name().to_str().is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit())))
        .filter(|p| {
            let comm = sys::read(p.path().join("comm")).unwrap_or_default();
            if GPU_IGNORE.contains(&comm.as_str()) {
                return false;
            }
            let Ok(fds) = fs::read_dir(p.path().join("fd")) else { return false };
            fds.flatten().any(|fd| {
                // /dev/nvidia0, /dev/nvidia1, ... (not nvidiactl, nvidia-uvm)
                fs::read_link(fd.path()).is_ok_and(|l| {
                    l.to_str().and_then(|l| l.strip_prefix("/dev/nvidia")).is_some_and(|n| {
                        !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
                    })
                })
            })
        })
        .count()
}

// ---------------------------------------------------------------------------
// Files and permissions

fn gid_of(group: &str) -> Option<u32> {
    sys::read("/etc/group")?.lines().find_map(|l| {
        let mut f = l.split(':');
        (f.next()? == group).then(|| f.nth(1)?.parse().ok())?
    })
}

fn set_group(path: &Path, gid: Option<u32>, mode: u32) {
    if let Some(gid) = gid {
        let r = chown(path, None, Some(gid))
            .and_then(|_| fs::set_permissions(path, fs::Permissions::from_mode(mode)));
        if let Err(e) = r {
            eprintln!("msi-center: couldn't set permissions on {}: {e}", path.display());
        }
    }
}

fn setup_files(gid: Option<u32>) -> io::Result<()> {
    let state = Path::new(MODE_FILE).parent().unwrap();
    fs::create_dir_all(state)?;
    set_group(state, gid, 0o775);
    if !Path::new(MODE_FILE).exists() {
        fs::write(MODE_FILE, Mode::Balanced.name())?;
    }
    set_group(Path::new(MODE_FILE), gid, 0o664);
    if !Path::new(RGB_FILE).exists() {
        fs::write(RGB_FILE, "off")?;
    }
    set_group(Path::new(RGB_FILE), gid, 0o664);
    fs::create_dir_all(Path::new(APPLIED_FILE).parent().unwrap())?;
    fix_permissions(gid);
    Ok(())
}

fn fix_permissions(gid: Option<u32>) {
    let mut paths: Vec<_> = GROUP_WRITABLE_EC.iter().map(|a| sys::ec(a)).collect();
    if let Some(b) = sys::battery() {
        paths.extend(GROUP_WRITABLE_BAT.iter().map(|a| b.join(a)));
    }
    for p in paths.iter().filter(|p| p.exists()) {
        set_group(p, gid, 0o664);
    }
}

// ---------------------------------------------------------------------------
// inotify directory watcher: wakes the daemon immediately when mode/rgb changes.

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

const IN_NONBLOCK: i32 = 0x0000_0800;
const IN_CLOEXEC: i32 = 0x0008_0000;
const IN_CLOSE_WRITE: u32 = 0x0000_0008;
const IN_MOVED_TO: u32 = 0x0000_0080;
const POLLIN: i16 = 0x0001;

unsafe extern "C" {
    fn inotify_init1(flags: i32) -> i32;
    fn inotify_add_watch(fd: i32, pathname: *const i8, mask: u32) -> i32;
    fn poll(fds: *mut PollFd, nfds: u64, timeout: i32) -> i32;
    fn read(fd: i32, buf: *mut std::ffi::c_void, count: usize) -> isize;
    fn close(fd: i32) -> i32;
}

struct DirWatcher {
    fd: i32,
}

impl DirWatcher {
    fn new(dir: &Path) -> Option<Self> {
        let cpath = CString::new(dir.to_str()?).ok()?;
        let fd = unsafe { inotify_init1(IN_NONBLOCK | IN_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        let wd = unsafe { inotify_add_watch(fd, cpath.as_ptr(), IN_CLOSE_WRITE | IN_MOVED_TO) };
        if wd < 0 {
            unsafe { close(fd) };
            return None;
        }
        Some(Self { fd })
    }

    fn wait(&self, timeout_ms: i32) {
        let mut pfd = PollFd { fd: self.fd, events: POLLIN, revents: 0 };
        let ready = unsafe { poll(&mut pfd, 1, timeout_ms) };
        if ready > 0 {
            let mut buf = [0u8; 512];
            while unsafe { read(self.fd, buf.as_mut_ptr().cast(), buf.len()) } > 0 {}
        }
    }
}

impl Drop for DirWatcher {
    fn drop(&mut self) {
        unsafe { close(self.fd) };
    }
}
