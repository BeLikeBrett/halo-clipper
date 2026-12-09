//! Bounded local logs and explicit, reviewable support exports. No telemetry.
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};
const MAX_BYTES: u64 = 2 * 1024 * 1024;
static PRIVATE_PATHS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
pub fn register_media(path: &Path) {
    let mut paths = PRIVATE_PATHS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap();
    paths.push(path.to_string_lossy().into_owned());
    if let Some(name) = path.file_name() {
        paths.push(name.to_string_lossy().into_owned());
    }
}
pub fn redact(text: &str) -> String {
    let mut out = text.to_string();
    if let Some(paths) = PRIVATE_PATHS.get() {
        if let Ok(paths) = paths.lock() {
            for p in paths.iter().filter(|p| !p.is_empty()) {
                out = out.replace(p, "[media]");
            }
        }
    }
    for var in ["HOME", "USERPROFILE", "APPDATA", "LOCALAPPDATA"] {
        if let Some(p) = std::env::var_os(var) {
            let p = p.to_string_lossy();
            if !p.is_empty() {
                out = out.replace(p.as_ref(), "[user-folder]");
            }
        }
    }
    out
}
pub fn log_dir() -> PathBuf {
    crate::platform::data_dir().join("logs")
}
struct Logger {
    file: Mutex<Option<std::fs::File>>,
}
impl log::Log for Logger {
    fn enabled(&self, m: &log::Metadata<'_>) -> bool {
        m.level() <= log::Level::Info
    }
    fn log(&self, r: &log::Record<'_>) {
        if !self.enabled(r.metadata()) {
            return;
        }
        let message = redact(&format!(
            "{} {} {}: {}\n",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            r.level(),
            r.target(),
            r.args()
        ));
        if let Ok(mut slot) = self.file.lock() {
            if slot
                .as_ref()
                .and_then(|f| f.metadata().ok())
                .is_some_and(|m| m.len() >= MAX_BYTES)
            {
                slot.take();
                let root = log_dir();
                let _ = std::fs::remove_file(root.join("halo-clipper.previous.log"));
                let _ = std::fs::rename(
                    root.join("halo-clipper.log"),
                    root.join("halo-clipper.previous.log"),
                );
                *slot = std::fs::File::create(root.join("halo-clipper.log")).ok();
            }
            if let Some(file) = slot.as_mut() {
                let _ = file.write_all(message.as_bytes());
                let _ = file.flush();
            }
        }
        eprint!("{message}");
    }
    fn flush(&self) {
        if let Ok(mut slot) = self.file.lock() {
            if let Some(f) = slot.as_mut() {
                let _ = f.flush();
            }
        }
    }
}
pub fn init() {
    let root = log_dir();
    let _ = std::fs::create_dir_all(&root);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("halo-clipper.log"))
        .ok();
    if let Err(e) = log::set_boxed_logger(Box::new(Logger {
        file: Mutex::new(file),
    })) {
        eprintln!("Could not initialize local log: {e}");
    }
    log::set_max_level(log::LevelFilter::Info);
    std::panic::set_hook(Box::new(|info| log::error!("Application panic: {info}")));
    log::info!(
        "Halo Clipper {} startup; OS={} ARCH={}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
}

// ─────────────────────────── Freeze detection ───────────────────────────
//
// A user-visible freeze is the UI thread not finishing a frame. Each frame
// marks named phases; a watchdog thread notices a frame running long and
// logs which phase it is stuck in *while it's stuck* (so a hard hang still
// leaves a trail), and a finished slow frame logs its per-phase timings.
// Slow GPU paints and decoder operations report themselves via [`slow`].

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Frames slower than this are logged with a phase breakdown.
const SLOW_FRAME_MS: u64 = 150;
/// The watchdog reports a frame still running after this long.
const STALL_MS: u64 = 400;

struct FrameClock {
    started: Option<Instant>,
    phase: &'static str,
    phase_started: Instant,
    phases: Vec<(&'static str, Duration)>,
}

static CLOCK: OnceLock<Mutex<FrameClock>> = OnceLock::new();
static STALL_REPORTED: AtomicBool = AtomicBool::new(false);
static FRAMES: AtomicU64 = AtomicU64::new(0);
static EVENTS: OnceLock<Mutex<std::collections::VecDeque<String>>> = OnceLock::new();
static BOOT: OnceLock<Instant> = OnceLock::new();
/// OpenGL renderer / version strings, captured when the preview starts.
static GL_INFO: OnceLock<String> = OnceLock::new();

fn clock() -> &'static Mutex<FrameClock> {
    CLOCK.get_or_init(|| {
        Mutex::new(FrameClock {
            started: None,
            phase: "idle",
            phase_started: Instant::now(),
            phases: Vec::new(),
        })
    })
}

fn uptime() -> String {
    let s = BOOT.get_or_init(Instant::now).elapsed().as_secs_f64();
    format!("{s:.1}s")
}

/// Remember a performance event for the report (and log it).
fn event(text: String) {
    log::warn!("{text}");
    let mut events = EVENTS
        .get_or_init(|| Mutex::new(std::collections::VecDeque::new()))
        .lock()
        .unwrap();
    events.push_back(format!("[{}] {text}", uptime()));
    while events.len() > 200 {
        events.pop_front();
    }
}

pub fn set_gl_info(info: String) {
    log::info!("OpenGL: {info}");
    let _ = GL_INFO.set(info);
}

/// Times one UI frame: begins on creation, ends (and reports if slow)
/// when dropped, whichever way `update` returns.
pub struct FrameGuard;
impl FrameGuard {
    pub fn begin() -> Self {
        frame_begin();
        FrameGuard
    }
}
impl Drop for FrameGuard {
    fn drop(&mut self) {
        frame_end();
    }
}

/// Start of a UI frame.
pub fn frame_begin() {
    let now = Instant::now();
    let mut c = clock().lock().unwrap();
    c.started = Some(now);
    c.phase = "frame start";
    c.phase_started = now;
    c.phases.clear();
    STALL_REPORTED.store(false, Ordering::Relaxed);
}

/// The UI thread moves on to `name` within the current frame.
pub fn phase(name: &'static str) {
    let now = Instant::now();
    let mut c = clock().lock().unwrap();
    let (prev, since) = (c.phase, c.phase_started);
    c.phases.push((prev, now - since));
    c.phase = name;
    c.phase_started = now;
}

/// End of a UI frame: logs it when it was slow.
pub fn frame_end() {
    let now = Instant::now();
    let mut c = clock().lock().unwrap();
    let Some(started) = c.started.take() else {
        return;
    };
    let (prev, since) = (c.phase, c.phase_started);
    c.phases.push((prev, now - since));
    c.phase = "idle / GPU paint";
    c.phase_started = now;
    FRAMES.fetch_add(1, Ordering::Relaxed);
    let total = now - started;
    if total.as_millis() as u64 >= SLOW_FRAME_MS {
        let mut parts: Vec<_> = c
            .phases
            .iter()
            .filter(|(_, d)| d.as_millis() >= 5)
            .map(|(n, d)| format!("{n} {}ms", d.as_millis()))
            .collect();
        if parts.is_empty() {
            parts.push("no single phase over 5ms".into());
        }
        drop(c);
        event(format!(
            "Slow frame: {}ms ({})",
            total.as_millis(),
            parts.join(", ")
        ));
    }
}

/// Logs `what` when it took longer than `limit_ms` since `since`. For work
/// outside the frame phases: GPU paint callbacks, decoder start-up, etc.
pub fn slow(what: &str, since: Instant, limit_ms: u64) {
    let took = since.elapsed().as_millis() as u64;
    if took >= limit_ms {
        event(format!("Slow {what}: {took}ms"));
    }
}

/// Watches the UI thread. Logs a frame that is still running past
/// [`STALL_MS`], with the phase it's stuck in, once per frame.
pub fn start_watchdog() {
    BOOT.get_or_init(Instant::now);
    let _ = std::thread::Builder::new()
        .name("freeze-watchdog".into())
        .spawn(|| loop {
            std::thread::sleep(Duration::from_millis(100));
            let stuck = {
                let c = clock().lock().unwrap();
                c.started
                    .map(|s| (s.elapsed(), c.phase, c.phase_started.elapsed()))
            };
            if let Some((frame, phase, in_phase)) = stuck {
                if frame.as_millis() as u64 >= STALL_MS
                    && !STALL_REPORTED.swap(true, Ordering::Relaxed)
                {
                    event(format!(
                        "UI FREEZE in progress: frame running {}ms, stuck in \"{phase}\" for {}ms",
                        frame.as_millis(),
                        in_phase.as_millis()
                    ));
                }
            }
        });
}

// ─────────────────────────── Detailed report ───────────────────────────

fn run(program: &str, args: &[&str]) -> Option<String> {
    let out = crate::platform::command(program).args(args).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// OS, CPU, memory and graphics hardware, gathered fresh.
fn system_info() -> String {
    let mut s = String::new();
    #[cfg(windows)]
    {
        let script = "$ErrorActionPreference='SilentlyContinue'; \
            $o=Get-CimInstance Win32_OperatingSystem; \
            'OS: '+$o.Caption+' '+$o.Version+' build '+$o.BuildNumber; \
            'Memory: '+[math]::Round($o.TotalVisibleMemorySize/1MB,1)+' GB total, '+[math]::Round($o.FreePhysicalMemory/1MB,1)+' GB free'; \
            Get-CimInstance Win32_Processor | ForEach-Object { 'CPU: '+$_.Name+' ('+$_.NumberOfCores+' cores / '+$_.NumberOfLogicalProcessors+' threads)' }; \
            Get-CimInstance Win32_VideoController | ForEach-Object { 'GPU: '+$_.Name+' | driver '+$_.DriverVersion+' ('+$_.DriverDate+') | '+$_.CurrentHorizontalResolution+'x'+$_.CurrentVerticalResolution+' @ '+$_.CurrentRefreshRate+' Hz' }; \
            $p=Get-CimInstance Win32_PageFileUsage; if ($p) { 'Page file: '+$p.CurrentUsage+' MB used of '+$p.AllocatedBaseSize+' MB' }; \
            Get-CimInstance Win32_LogicalDisk -Filter \"DriveType=3\" | ForEach-Object { 'Disk '+$_.DeviceID+' '+[math]::Round($_.FreeSpace/1GB,1)+' GB free of '+[math]::Round($_.Size/1GB,1)+' GB' }; \
            $d=Get-MpComputerStatus; if ($d) { 'Defender real-time protection: '+$d.RealTimeProtectionEnabled }; \
            $pw=powercfg /getactivescheme; if ($pw) { 'Power plan: '+$pw }";
        match run(
            "powershell.exe",
            &["-NoProfile", "-NonInteractive", "-Command", script],
        ) {
            Some(text) => s.push_str(&text),
            None => s.push_str(&run("cmd", &["/c", "ver"]).unwrap_or_else(|| "OS: unknown".into())),
        }
        s.push('\n');
    }
    #[cfg(not(windows))]
    {
        let read = |p: &str| std::fs::read_to_string(p).unwrap_or_default();
        let os = read("/etc/os-release");
        let pretty = os
            .lines()
            .find_map(|l| l.strip_prefix("PRETTY_NAME="))
            .unwrap_or("unknown")
            .trim_matches('"');
        s.push_str(&format!(
            "OS: {pretty} | kernel {}\n",
            run("uname", &["-r"]).unwrap_or_default()
        ));
        let cpu = read("/proc/cpuinfo");
        let model = cpu
            .lines()
            .find_map(|l| l.strip_prefix("model name"))
            .map(|l| l.trim_start_matches([' ', '\t', ':']))
            .unwrap_or("unknown");
        let threads = cpu.lines().filter(|l| l.starts_with("processor")).count();
        s.push_str(&format!("CPU: {model} ({threads} threads)\n"));
        let mem = read("/proc/meminfo");
        let kb = |key: &str| {
            mem.lines()
                .find_map(|l| l.strip_prefix(key))
                .and_then(|v| v.split_whitespace().next()?.parse::<f64>().ok())
                .map(|k| k / 1_048_576.0)
                .unwrap_or(0.0)
        };
        s.push_str(&format!(
            "Memory: {:.1} GB total, {:.1} GB available, swap {:.1} GB free of {:.1} GB\n",
            kb("MemTotal:"),
            kb("MemAvailable:"),
            kb("SwapFree:"),
            kb("SwapTotal:")
        ));
        if let Some(gpus) = run("lspci", &["-nn"]) {
            for l in gpus.lines().filter(|l| {
                l.contains("VGA") || l.contains("3D controller") || l.contains("Display")
            }) {
                s.push_str(&format!("GPU: {l}\n"));
            }
        }
        for var in ["XDG_SESSION_TYPE", "XDG_CURRENT_DESKTOP", "WAYLAND_DISPLAY"] {
            if let Some(v) = std::env::var_os(var) {
                s.push_str(&format!("{var}={}\n", v.to_string_lossy()));
            }
        }
    }
    s
}

fn media_tools() -> String {
    let mut s = String::new();
    for tool in ["ffmpeg", "ffprobe"] {
        match run(tool, &["-hide_banner", "-version"]) {
            Some(v) => {
                s.push_str(v.lines().next().unwrap_or(""));
                s.push('\n');
                if let Some(cfg) = v.lines().find(|l| l.starts_with("configuration:")) {
                    s.push_str(&format!("  {cfg}\n"));
                }
            }
            None => s.push_str(&format!("{tool}: NOT FOUND\n")),
        }
    }
    if let Some(h) = run("ffmpeg", &["-hide_banner", "-hwaccels"]) {
        s.push_str(&format!("ffmpeg {}\n", h.replace('\n', " ")));
    }
    // SAFETY: a plain getter with no arguments or preconditions.
    let api = unsafe { libmpv2_sys::mpv_client_api_version() };
    s.push_str(&format!(
        "libmpv client API: {}.{}\n",
        api >> 16,
        api & 0xffff
    ));
    s
}

/// Writes the full report. `description` is what the user typed;
/// `context` is app state from the UI thread. Media names and the user's
/// folder are redacted. Slow (runs system tools): call off the UI thread.
pub fn export(path: &Path, description: &str, context: &str) -> anyhow::Result<()> {
    log::logger().flush();
    let mut report = format!(
        "Halo Clipper problem report\n\
         ===========================\n\
         Version: {}  ({} {})\n\
         Uptime: {}   UI frames drawn: {}\n\n\
         What happened (from the user):\n{}\n\n\
         Media file names and your user folder are replaced with [media] / \
         [user-folder]. Media files themselves are never included.\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        uptime(),
        FRAMES.load(Ordering::Relaxed),
        if description.trim().is_empty() {
            "(no description)"
        } else {
            description.trim()
        },
    );
    report.push_str("\n--- System ---\n");
    report.push_str(&system_info());
    report.push_str(&format!(
        "OpenGL: {}\n",
        GL_INFO.get().map(String::as_str).unwrap_or("not started")
    ));
    report.push_str("\n--- Media tools ---\n");
    report.push_str(&media_tools());
    report.push_str("\n--- App state ---\n");
    report.push_str(context);
    report.push_str("\n\n--- Freezes and slow operations (this session) ---\n");
    let events = EVENTS
        .get()
        .map(|e| e.lock().unwrap().iter().cloned().collect::<Vec<_>>())
        .unwrap_or_default();
    if events.is_empty() {
        report.push_str("None recorded.\n");
    } else {
        for e in events {
            report.push_str(&e);
            report.push('\n');
        }
    }
    for name in [
        "halo-clipper.previous.log",
        "halo-clipper.log",
        "update-install.log",
    ] {
        if let Ok(file) = std::fs::File::open(log_dir().join(name)) {
            let mut text = String::new();
            let _ = file.take(MAX_BYTES).read_to_string(&mut text);
            report.push_str(&format!("\n--- {name} ---\n{text}"));
        }
    }
    std::fs::write(path, redact(&report))?;
    Ok(())
}

/// Where "Send logs" saves: the Desktop, else Downloads, else home.
pub fn report_path() -> std::path::PathBuf {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = ["Desktop", "Downloads"]
        .iter()
        .map(|d| home.join(d))
        .find(|d| d.is_dir())
        .unwrap_or(home);
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    // Civil date from Unix days (Howard Hinnant), UTC.
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    dir.join(format!(
        "Halo-Clipper-report-{y:04}-{m:02}-{d:02}-{:02}{:02}{:02}.txt",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    ))
}

#[cfg(test)]
mod tests {
    #[test]
    fn freezes_are_caught_and_land_in_a_detailed_report() {
        super::start_watchdog();
        super::frame_begin();
        super::phase("live preview sync");
        std::thread::sleep(std::time::Duration::from_millis(650));
        super::frame_end();
        super::slow(
            "video decoder start",
            std::time::Instant::now() - std::time::Duration::from_millis(90),
            60,
        );
        let path = std::env::temp_dir().join(format!("halo-report-{}.txt", std::process::id()));
        super::export(&path, "froze when I pressed play", "Mode: Advanced\n").unwrap();
        let report = std::fs::read_to_string(&path).unwrap();
        if std::env::var_os("HALO_KEEP_REPORT").is_none() {
            let _ = std::fs::remove_file(&path);
        }
        for needle in [
            "froze when I pressed play",
            "--- System ---",
            "CPU:",
            "Memory:",
            "--- Media tools ---",
            "ffmpeg version",
            "Mode: Advanced",
            "UI FREEZE in progress",
            "stuck in \"live preview sync\"",
            "Slow frame: ",
            "live preview sync 6",
            "Slow video decoder start: 90ms",
        ] {
            assert!(report.contains(needle), "missing {needle:?} in:\n{report}");
        }
        let name = super::report_path();
        let file = name.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            file.starts_with("Halo-Clipper-report-20") && file.ends_with(".txt"),
            "{file}"
        );
    }

    #[test]
    fn media_paths_and_names_are_redacted() {
        super::register_media(std::path::Path::new("/private/videos/game-secret.mp4"));
        let redacted = super::redact("failed /private/videos/game-secret.mp4: game-secret.mp4");
        assert!(!redacted.contains("game-secret"));
        assert!(redacted.contains("[media]"));
    }
}
