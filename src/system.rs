use crate::config::{Config, Metric};
use libloading::Library;
mod fdinfo;
#[cfg(test)]
mod fixture;
mod gpu;
mod worker;

pub use gpu::gpu_devices;
use gpu::skip;
pub use worker::SystemClient;

use std::{
    collections::HashMap,
    ffi::{CString, c_char, c_void},
    fmt::Write as _,
    fs::{self, File},
    io::{self, BufRead, BufReader, ErrorKind, Read, Write},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, TryRecvError},
    time::{Duration, Instant},
};

type Device = *mut c_void;

#[repr(C)]
#[derive(Default)]
struct Util {
    gpu: u32,
    memory: u32,
}

#[repr(C)]
#[derive(Default)]
struct Memory {
    total: u64,
    free: u64,
    used: u64,
}

struct Nvml {
    _library: Library,
    device: Device,
    shutdown: unsafe extern "C" fn() -> i32,
    utilization: unsafe extern "C" fn(Device, *mut Util) -> i32,
    memory: unsafe extern "C" fn(Device, *mut Memory) -> i32,
    temp: unsafe extern "C" fn(Device, u32, *mut u32) -> i32,
    clock: unsafe extern "C" fn(Device, u32, *mut u32) -> i32,
    power: unsafe extern "C" fn(Device, *mut u32) -> i32,
    fan: Option<unsafe extern "C" fn(Device, *mut u32) -> i32>,
}

impl Nvml {
    /// `pci: None` opens device index 0; `Some("0000:01:00.0")` opens by PCI bus id.
    fn open(pci: Option<&str>) -> Option<Self> {
        unsafe {
            let lib = Library::new("libnvidia-ml.so.1").ok()?;
            let init = *lib
                .get::<unsafe extern "C" fn() -> i32>(b"nvmlInit_v2")
                .ok()?;
            let shutdown = *lib
                .get::<unsafe extern "C" fn() -> i32>(b"nvmlShutdown")
                .ok()?;
            let by_index = lib
                .get::<unsafe extern "C" fn(u32, *mut Device) -> i32>(
                    b"nvmlDeviceGetHandleByIndex_v2",
                )
                .ok()
                .map(|s| *s);
            let by_pci = lib
                .get::<unsafe extern "C" fn(*const c_char, *mut Device) -> i32>(
                    b"nvmlDeviceGetHandleByPciBusId_v2",
                )
                .or_else(|_| {
                    lib.get::<unsafe extern "C" fn(*const c_char, *mut Device) -> i32>(
                        b"nvmlDeviceGetHandleByPciBusId",
                    )
                })
                .ok()
                .map(|s| *s);
            let bus_id = match pci {
                Some(id) => Some(CString::new(gpu::parse_id(id)?).ok()?),
                None => None,
            };
            if bus_id.is_some() && by_pci.is_none() || bus_id.is_none() && by_index.is_none() {
                return None;
            }
            let utilization = *lib.get(b"nvmlDeviceGetUtilizationRates").ok()?;
            let memory = *lib.get(b"nvmlDeviceGetMemoryInfo").ok()?;
            let temp = *lib.get(b"nvmlDeviceGetTemperature").ok()?;
            let clock = *lib.get(b"nvmlDeviceGetClockInfo").ok()?;
            let power = *lib.get(b"nvmlDeviceGetPowerUsage").ok()?;
            let fan = lib
                .get::<unsafe extern "C" fn(Device, *mut u32) -> i32>(b"nvmlDeviceGetFanSpeed")
                .ok()
                .map(|s| *s);
            if init() != 0 {
                return None;
            }
            let mut device = std::ptr::null_mut();
            let status = match (&bus_id, by_pci, by_index) {
                (Some(id), Some(lookup), _) => lookup(id.as_ptr(), &mut device),
                (None, _, Some(lookup)) => lookup(0, &mut device),
                _ => -1,
            };
            if status != 0 {
                shutdown();
                return None;
            }
            Some(Self {
                _library: lib,
                device,
                shutdown,
                utilization,
                memory,
                temp,
                clock,
                power,
                fan,
            })
        }
    }

    /// Queries only what is shown: every call takes locks in the driver the game is using.
    fn write_snapshot(&self, skip: u8, out: &mut impl Write) -> io::Result<()> {
        let want = |field| skip & field == 0;
        let (mut util, mut temp, mut sm_clk, mut mem_clk, mut power, mut fan) =
            (Util::default(), 0, 0, 0, 0, 0);
        let mut mem = Memory::default();
        unsafe {
            let util_ok = want(skip::UTIL) && (self.utilization)(self.device, &mut util) == 0;
            let temp_ok = want(skip::TEMP) && (self.temp)(self.device, 0, &mut temp) == 0;
            let sm_ok = want(skip::CORE_CLOCK) && (self.clock)(self.device, 0, &mut sm_clk) == 0;
            let mem_clk_ok =
                want(skip::MEM_CLOCK) && (self.clock)(self.device, 2, &mut mem_clk) == 0;
            let power_ok = want(skip::POWER) && (self.power)(self.device, &mut power) == 0;
            let fan_ok = want(skip::FAN) && self.fan.is_some_and(|f| f(self.device, &mut fan) == 0);
            let mem_ok = want(skip::VRAM) && (self.memory)(self.device, &mut mem) == 0;

            let mut field = |ok: bool, v: u64, sep: &str| -> io::Result<()> {
                if ok {
                    write!(out, "{v}{sep}")
                } else {
                    write!(out, "-{sep}")
                }
            };
            field(util_ok, u64::from(util.gpu), " ")?;
            field(util_ok, u64::from(util.memory), " ")?;
            field(temp_ok, u64::from(temp), " ")?;
            field(sm_ok, u64::from(sm_clk), " ")?;
            field(mem_clk_ok, u64::from(mem_clk), " ")?;
            field(power_ok, u64::from(power), " ")?;
            field(fan_ok, u64::from(fan), " ")?;
            field(mem_ok, mem.used, " ")?;
            field(mem_ok, mem.total, "\n")?;
        }
        out.flush()
    }
}

impl Drop for Nvml {
    fn drop(&mut self) {
        unsafe {
            (self.shutdown)();
        }
    }
}

/// Default `--nvml` entry point. Reads an optional PCI id from the argument after `--nvml`, which
/// is how the client passes the selected GPU, so `main` needs no change to support selection.
pub fn nvml_worker() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    let selection = args
        .iter()
        .position(|a| a == "--nvml")
        .and_then(|i| args.get(i + 1))
        .map(String::as_str);
    nvml_worker_for(selection)
}

/// NVML worker for `selection`: `None`/empty is device index 0, otherwise a PCI bus id (with or
/// without the `pci:` prefix). A selection NVML cannot open exits non-zero instead of falling back
/// to another GPU.
pub fn nvml_worker_for(selection: Option<&str>) -> i32 {
    unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
    }
    let selection = selection.filter(|s| !s.trim().is_empty());
    let Some(nvml) = Nvml::open(selection) else {
        return 1;
    };
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = io::BufWriter::new(stdout.lock());
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                // The line names the fields to leave out; an empty one asks for everything.
                let skip = line.trim().parse().unwrap_or(0);
                if nvml.write_snapshot(skip, &mut writer).is_err() {
                    break;
                }
            }
        }
    }
    0
}

fn push_part(out: &mut String, part: impl FnOnce(&mut String)) {
    if !out.is_empty() {
        out.push_str("  ");
    }
    part(out);
}

#[derive(Clone, Copy, Default)]
struct GpuSnapshot {
    util: Option<u64>,
    temp: Option<u64>,
    sm_clock: Option<u64>,
    mem_clock: Option<u64>,
    power_mw: Option<u64>,
    fan: Option<u64>,
    vram_used: Option<u64>,
    vram_total: Option<u64>,
    /// `util` is the game process's render-engine activity, not whole-device load.
    util_process_only: bool,
}

impl GpuSnapshot {
    fn parse(line: &str) -> Option<Self> {
        let mut cols = line.split_ascii_whitespace();
        let opt = |tok: Option<&str>| tok.and_then(|v| (v != "-").then(|| v.parse().ok())?);
        let util = opt(cols.next());
        let _mem_util = opt(cols.next());
        let temp = opt(cols.next());
        let sm_clock = opt(cols.next());
        let mem_clock = opt(cols.next());
        let power_mw = opt(cols.next());
        let fan = opt(cols.next());
        let vram_used = opt(cols.next());
        let vram_total = opt(cols.next());
        Some(Self {
            util,
            temp,
            sm_clock,
            mem_clock,
            power_mw,
            fan,
            vram_used,
            vram_total,
            util_process_only: false,
        })
    }

    fn format_gpu(self, config: &Config) -> Option<String> {
        let mut out = String::new();
        let mut any = false;
        // Unavailable values show as "—" so the rest of the tile still renders.
        let mut part = |value: Option<String>| {
            push_part(&mut out, |s| match value {
                Some(v) => {
                    any = true;
                    s.push_str(&v);
                }
                None => s.push('—'),
            });
        };
        if config.wants_field(Metric::Gpu, "util") {
            // Process-only figures are labelled so they are never read as whole-GPU load.
            let suffix = if self.util_process_only { " proc" } else { "" };
            part(self.util.map(|u| format!("{u}%{suffix}")));
        }
        if config.wants_field(Metric::Gpu, "temp") {
            part(self.temp.map(|t| format!("{t}°C")));
        }
        if config.wants_field(Metric::Gpu, "clock") {
            part(self.sm_clock.map(|c| format!("{c}MHz")));
        }
        if config.wants_field(Metric::Gpu, "power") {
            part(self.power_mw.map(|p| format!("{}W", (p + 500) / 1000)));
        }
        if config.wants_field(Metric::Gpu, "fan")
            && let Some(f) = self.fan
        {
            part(Some(format!("F{f}%")));
        }
        any.then_some(out)
    }

    fn format_vram(self, config: &Config) -> Option<String> {
        let mut out = String::new();
        let mut any = false;
        let mut part = |value: Option<String>| {
            push_part(&mut out, |s| match value {
                Some(v) => {
                    any = true;
                    s.push_str(&v);
                }
                None => s.push('—'),
            });
        };
        if config.wants_field(Metric::Vram, "used") {
            part(self.vram_used.zip(self.vram_total).map(|(used, total)| {
                format!(
                    "{:.1} / {:.1} GiB",
                    used as f64 / 1073741824.,
                    total as f64 / 1073741824.
                )
            }));
        }
        if config.wants_field(Metric::Vram, "clock")
            && let Some(clk) = self.mem_clock
        {
            part(Some(format!("{clk}MHz")));
        }
        any.then_some(out)
    }
}

/// Kills a helper process without letting `waitpid` block the GTK thread. A worker stuck in an
/// uninterruptible driver call only dies once the call returns, so reaping moves to a thread then.
pub fn reap(mut child: Child) {
    let _ = child.kill();
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    // If no thread can be spawned, dropping the handle leaves a zombie rather than a frozen HUD.
    let _ = std::thread::Builder::new()
        .name("vitals-reap".into())
        .spawn(move || {
            let _ = child.wait();
        });
}

/// NVML calls can stall for seconds when the driver is busy or the GPU is lost.
const NVML_REPLY_TIMEOUT: Duration = Duration::from_secs(4);
const NVML_RETRY: Duration = Duration::from_secs(15);

#[derive(Default)]
struct NvmlClient {
    child: Option<Child>,
    buf: Vec<u8>,
    latest: Option<(Instant, GpuSnapshot)>,
    retry: Option<Instant>,
    /// When the one outstanding request was written. Requests never queue behind a slow worker,
    /// so the pipe cannot fill and every reply is fresh.
    pending: Option<Instant>,
    /// PCI bus id of the GPU the worker opens; `None` is device index 0.
    pci: Option<String>,
    /// Fields the worker should not query (see [`gpu::skip`]).
    skip: u8,
}

fn worker_command(exe: PathBuf, pci: Option<&str>) -> Command {
    let mut command = Command::new(exe);
    command.arg("--nvml").args(pci);
    command
}

fn spawn_worker(pci: Option<&str>) -> io::Result<Child> {
    worker_command(std::env::current_exe()?, pci)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
}

impl NvmlClient {
    fn sample(&mut self, active: bool) -> Option<GpuSnapshot> {
        let pci = self.pci.clone();
        self.sample_with(active, move || spawn_worker(pci.as_deref()))
    }

    fn sample_with(
        &mut self,
        active: bool,
        spawn: impl FnOnce() -> io::Result<Child>,
    ) -> Option<GpuSnapshot> {
        if !active {
            self.stop();
            return None;
        }
        if let Some(child) = &mut self.child {
            if !matches!(child.try_wait(), Ok(None)) {
                return self.failed();
            }
        } else {
            if self.retry.is_some_and(|t| Instant::now() < t) {
                return None;
            }
            let Ok(child) = spawn() else {
                return self.failed();
            };
            // Both pipe ends stay non-blocking: a stalled worker must never stall GTK.
            let nonblocking = [
                child.stdin.as_ref().map(AsRawFd::as_raw_fd),
                child.stdout.as_ref().map(AsRawFd::as_raw_fd),
            ]
            .into_iter()
            .all(|fd| {
                fd.is_some_and(|fd| unsafe {
                    libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) != -1
                })
            });
            self.child = Some(child);
            if !nonblocking {
                return self.failed();
            }
            self.retry = None;
        }
        let child = self.child.as_mut()?;
        if let Some(stdout) = child.stdout.as_mut() {
            let mut chunk = [0u8; 1024];
            loop {
                match stdout.read(&mut chunk) {
                    Ok(0) => return self.failed(),
                    Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(_) => return self.failed(),
                }
                if self.buf.len() > 8192 {
                    return self.failed();
                }
            }
        }
        if let Some(end) = self.buf.iter().rposition(|b| *b == b'\n') {
            for line in self.buf[..end].split(|b| *b == b'\n') {
                if let Ok(text) = std::str::from_utf8(line)
                    && let Some(snap) = GpuSnapshot::parse(text)
                {
                    self.latest = Some((Instant::now(), snap));
                }
            }
            self.buf.drain(..=end);
            self.pending = None;
        }
        match self.pending {
            Some(sent) if sent.elapsed() > NVML_REPLY_TIMEOUT => {
                // Hung worker: replace it after the normal retry delay.
                return self.failed();
            }
            Some(_) => {}
            None => {
                let request = format!("{}\n", self.skip);
                match self
                    .child
                    .as_mut()?
                    .stdin
                    .as_mut()?
                    .write(request.as_bytes())
                {
                    Ok(n) if n == request.len() => self.pending = Some(Instant::now()),
                    Ok(_) | Err(_) => return self.failed(),
                }
            }
        }
        self.latest
            .filter(|(t, _)| t.elapsed() <= Duration::from_secs(5))
            .map(|(_, snap)| snap)
    }

    // Back off from the failure, not from startup. A healthy worker can be switched or
    // restarted immediately even when its previous lifetime was shorter than NVML_RETRY.
    fn failed(&mut self) -> Option<GpuSnapshot> {
        self.stop();
        self.retry = Some(Instant::now() + NVML_RETRY);
        None
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            drop(child.stdin.take());
            reap(child);
        }
        self.buf.clear();
        self.latest = None;
        self.pending = None;
        self.retry = None;
    }
}

impl Drop for NvmlClient {
    fn drop(&mut self) {
        self.stop();
    }
}

fn read_into(path: impl AsRef<Path>, buf: &mut String) -> Option<()> {
    buf.clear();
    let mut file = File::open(path).ok()?;
    file.read_to_string(buf).ok()?;
    Some(())
}

fn numeric(path: impl AsRef<Path>, buf: &mut String) -> Option<u64> {
    read_into(path, buf)?;
    buf.trim().parse().ok()
}

fn cpu_ticks(buf: &mut String) -> Option<(u64, u64)> {
    buf.clear();
    let file = File::open("/proc/stat").ok()?;
    BufReader::new(file).read_line(buf).ok()?;
    let mut values = buf
        .split_ascii_whitespace()
        .skip(1)
        .take(8)
        .map(str::parse::<u64>);
    let (mut total, mut idle) = (0, 0);
    for i in 0..8 {
        let v = values.next()?.ok()?;
        total += v;
        if i == 3 || i == 4 {
            idle += v;
        }
    }
    Some((total, idle))
}

fn ram(buf: &mut String, show_used: bool, show_swap: bool) -> Option<String> {
    if !show_used && !show_swap {
        return None;
    }
    read_into("/proc/meminfo", buf)?;
    let (mut total, mut available, mut swap_total, mut swap_free) = (None, None, None, None);
    for line in buf.lines() {
        let mut fields = line.split_ascii_whitespace();
        match fields.next() {
            Some("MemTotal:") => total = fields.next().and_then(|v| v.parse::<u64>().ok()),
            Some("MemAvailable:") => available = fields.next().and_then(|v| v.parse::<u64>().ok()),
            Some("SwapTotal:") => swap_total = fields.next().and_then(|v| v.parse::<u64>().ok()),
            Some("SwapFree:") => swap_free = fields.next().and_then(|v| v.parse::<u64>().ok()),
            _ => {}
        }
        if total.is_some() && available.is_some() && swap_total.is_some() && swap_free.is_some() {
            break;
        }
    }
    let mut out = String::new();
    if show_used {
        let (total, available) = (total?, available?);
        push_part(&mut out, |s| {
            let _ = write!(
                s,
                "{:.1} / {:.1} GiB",
                total.saturating_sub(available) as f64 / 1048576.,
                total as f64 / 1048576.
            );
        });
    }
    if show_swap && let (Some(st), Some(sf)) = (swap_total, swap_free) {
        let swap_used_gib = st.saturating_sub(sf) as f64 / 1048576.;
        if !show_used {
            let swap_total_gib = st as f64 / 1048576.;
            push_part(&mut out, |s| {
                let _ = write!(s, "SW {swap_used_gib:.1} / {swap_total_gib:.1} GiB");
            });
        } else if swap_used_gib >= 0.1 {
            push_part(&mut out, |s| {
                let _ = write!(s, "+SW {swap_used_gib:.1}G");
            });
        }
    }
    (!out.is_empty()).then_some(out)
}

// Refresh even empty discoveries. A sensor or interface absent at startup can appear later.
const DEVICE_RESCAN: Duration = Duration::from_secs(15);

#[derive(Default)]
struct Discovery<T>(Option<(Instant, T)>);

impl<T> Discovery<T> {
    fn get(&mut self, now: Instant, discover: impl FnOnce() -> T) -> &T {
        if self
            .0
            .as_ref()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) >= DEVICE_RESCAN)
        {
            self.0 = None;
        }
        &self.0.get_or_insert_with(|| (now, discover())).1
    }
}

#[derive(Default)]
struct Sensors {
    cpu: Option<PathBuf>,
    nvmes: Vec<PathBuf>,
}

impl Sensors {
    // Both temperature tiles use the same hwmon directory. Inspect its device names only once.
    fn discover(root: &Path) -> Self {
        let mut sensors = Self::default();
        let Ok(entries) = fs::read_dir(root) else {
            return sensors;
        };
        for entry in entries.flatten() {
            let dir = entry.path();
            let Ok(name) = fs::read_to_string(dir.join("name")) else {
                continue;
            };
            match name.trim() {
                "k10temp" | "coretemp" | "zenpower" if sensors.cpu.is_none() => {
                    sensors.cpu = Some(dir.join("temp1_input"));
                }
                "nvme" => sensors.nvmes.push(dir.join("temp1_input")),
                _ => {}
            }
        }
        sensors
    }
}

/// NVMe temperatures. Reading one sends a command to the drive and waits for it, which can take
/// long while the drive is busy (a game streaming assets), so it happens rarely and on a thread.
#[derive(Default)]
struct DriveTemp {
    /// The one read in flight. It outlives `forget`, so a blocked drive never collects threads.
    reading: Option<Receiver<Option<u64>>>,
    next: Option<Instant>,
    latest: Option<(Instant, u64)>,
}

impl DriveTemp {
    const INTERVAL: Duration = Duration::from_secs(10);
    const MAX_AGE: Duration = Duration::from_secs(30);

    /// The hottest drive in millidegrees, as of the last finished read.
    fn get(&mut self, paths: &[PathBuf], now: Instant) -> Option<u64> {
        if let Some(reading) = &self.reading {
            match reading.try_recv() {
                Ok(value) => {
                    self.latest = value.map(|v| (now, v));
                    self.reading = None;
                }
                Err(TryRecvError::Disconnected) => self.reading = None,
                Err(TryRecvError::Empty) => (),
            }
        }
        if self.reading.is_none() && !paths.is_empty() && self.next.is_none_or(|t| now >= t) {
            self.next = Some(now + Self::INTERVAL);
            let paths = paths.to_vec();
            let (tx, rx) = mpsc::channel();
            let spawned = std::thread::Builder::new()
                .name("vitals-nvme".into())
                .spawn(move || {
                    let mut buf = String::new();
                    let hottest = paths.iter().filter_map(|p| numeric(p, &mut buf)).max();
                    let _ = tx.send(hottest.filter(|t| *t > 0));
                });
            self.reading = spawned.is_ok().then_some(rx);
        }
        self.latest
            .filter(|(at, _)| now.saturating_duration_since(*at) <= Self::MAX_AGE)
            .map(|(_, temp)| temp)
    }

    fn forget(&mut self) {
        self.latest = None;
        self.next = None;
    }
}

fn cpufreq_paths(root: &Path) -> Vec<PathBuf> {
    // Many CPUs can share a single policy. Read one frequency per policy on modern
    // kernels and retain the per-CPU fallback for systems exposing only those paths.
    for (dir, prefix, file) in [
        (root.join("cpufreq"), "policy", "scaling_cur_freq"),
        (root.to_owned(), "cpu", "cpufreq/scaling_cur_freq"),
    ] {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        let paths: Vec<_> = entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name();
                let rest = name.to_str()?.strip_prefix(prefix)?;
                if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let path = entry.path().join(file);
                path.exists().then_some(path)
            })
            .collect();
        if !paths.is_empty() {
            return paths;
        }
    }
    Vec::new()
}

fn physical_nics(root: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            p.join("device")
                .exists()
                .then(|| e.file_name().to_string_lossy().into_owned())
        })
        .collect()
}

/// Difference each interface separately. Adding a NIC with large lifetime counters must
/// not create a traffic spike, and unplugging a NIC must not cancel another NIC's traffic.
#[derive(Default)]
struct Network {
    previous: HashMap<String, (Instant, u64, u64)>,
}

impl Network {
    fn rates(&mut self, text: &str, nics: &[String], now: Instant) -> Option<(f64, f64)> {
        let mut rates = None;
        for line in text.lines().skip(2) {
            let Some((iface, rest)) = line.split_once(':') else {
                continue;
            };
            let iface = iface.trim();
            if iface == "lo" || (!nics.is_empty() && !nics.iter().any(|n| n == iface)) {
                continue;
            }
            let mut cols = rest.split_ascii_whitespace();
            let Some(rx) = cols.next().and_then(|v| v.parse::<u64>().ok()) else {
                continue;
            };
            let Some(tx) = cols.nth(7).and_then(|v| v.parse::<u64>().ok()) else {
                continue;
            };
            let current = (now, rx, tx);
            let Some(prev) = self.previous.get_mut(iface) else {
                self.previous.insert(iface.to_owned(), current);
                continue;
            };
            let (at, prev_rx, prev_tx) = std::mem::replace(prev, current);
            let dt = now.duration_since(at).as_secs_f64();
            if dt > 0.1 && rx >= prev_rx && tx >= prev_tx {
                let (rx_rate, tx_rate) = rates.get_or_insert((0., 0.));
                *rx_rate += (rx - prev_rx) as f64 / dt;
                *tx_rate += (tx - prev_tx) as f64 / dt;
            }
        }
        self.previous.retain(|_, (at, _, _)| *at == now);
        rates
    }
}

fn format_rate(bytes_per_sec: f64) -> String {
    if bytes_per_sec >= 1048576. {
        format!("{:.1}M/s", bytes_per_sec / 1048576.)
    } else if bytes_per_sec >= 1024. {
        format!("{:.0}K/s", bytes_per_sec / 1024.)
    } else {
        format!("{:.0}B/s", bytes_per_sec)
    }
}

fn format_uptime(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

#[derive(Default)]
pub struct System {
    gpu: gpu::GpuMonitor,
    game_generation: u64,
    ticks: Option<(u64, u64)>,
    sensors: Discovery<Sensors>,
    drive_temp: DriveTemp,
    cpufreqs: Discovery<Vec<PathBuf>>,
    nics: Discovery<Vec<String>>,
    proc_prev: Option<(u32, u64, u64)>,
    io_prev: Option<(u32, Instant, u64, u64)>,
    network: Network,
    buf: String,
    path_buf: String,
}

impl System {
    /// Discard process deltas and mark pending GPU replies as referring to an old game.
    pub fn game_changed(&mut self) {
        self.game_generation = self.game_generation.wrapping_add(1);
        self.proc_prev = None;
        self.io_prev = None;
    }

    pub fn release(&mut self) {
        self.gpu.stop();
        self.ticks = None;
        self.game_changed();
        self.network.previous.clear();
        self.sensors = Discovery::default();
        self.drive_temp.forget();
        self.cpufreqs = Discovery::default();
        self.nics = Discovery::default();
        if self.buf.capacity() > 16384 {
            self.buf = String::new();
        }
    }

    /// Selects the GPU to monitor: a `GpuChoice::id`, or `None`/`""`/`"auto"` for automatic
    /// (NVIDIA device 0 when present, as before). Switching restarts the backend.
    pub fn set_gpu(&mut self, selection: Option<&str>) {
        self.gpu.set_selection(selection);
    }

    pub fn sample(
        &mut self,
        config: &Config,
        pid: Option<u32>,
        mut emit: impl FnMut(Metric, String),
    ) {
        let wants_gpu = config.wants(Metric::Gpu);
        let wants_vram = config.wants(Metric::Vram);
        let request = gpu::Request {
            pid,
            generation: self.game_generation,
            want_util: config.wants_field(Metric::Gpu, "util"),
            skip: skip::unused(config),
        };
        let snap = self.gpu.sample(wants_gpu || wants_vram, request);
        if wants_gpu {
            emit(
                Metric::Gpu,
                snap.and_then(|s| s.format_gpu(config))
                    .unwrap_or_else(|| "--".into()),
            );
        }
        if wants_vram {
            emit(
                Metric::Vram,
                snap.and_then(|s| s.format_vram(config))
                    .unwrap_or_else(|| "--".into()),
            );
        }
        if config.wants(Metric::Ram) {
            let show_used = config.wants_field(Metric::Ram, "used");
            let show_swap = config.wants_field(Metric::Ram, "swap");
            emit(
                Metric::Ram,
                ram(&mut self.buf, show_used, show_swap).unwrap_or_else(|| "--".into()),
            );
        }

        let cpu_usage = config.wants_field(Metric::Cpu, "usage");
        let cpu_temp = config.wants_field(Metric::Cpu, "temp");
        let cpu_clock = config.wants_field(Metric::Cpu, "clock");
        let proc_cpu = config.wants_field(Metric::GameProc, "cpu");
        let sys_ticks = if cpu_usage || proc_cpu {
            cpu_ticks(&mut self.buf)
        } else {
            None
        };

        if config.wants(Metric::Cpu) {
            let mut out = String::new();
            if cpu_usage {
                let usage = sys_ticks
                    .zip(self.ticks)
                    .and_then(|((total, idle), (prev_total, prev_idle))| {
                        let elapsed = total.checked_sub(prev_total)?;
                        (elapsed > 0).then(|| {
                            format!(
                                "{:.0}%",
                                100. * elapsed.saturating_sub(idle.saturating_sub(prev_idle))
                                    as f64
                                    / elapsed as f64
                            )
                        })
                    })
                    .unwrap_or_else(|| "--%".into());
                self.ticks = sys_ticks;
                push_part(&mut out, |s| s.push_str(&usage));
            } else {
                self.ticks = None;
            }
            if cpu_temp {
                let sensors = self.sensors.get(Instant::now(), || {
                    Sensors::discover(Path::new("/sys/class/hwmon"))
                });
                let temp = sensors
                    .cpu
                    .as_deref()
                    .and_then(|p| numeric(p, &mut self.buf))
                    .map_or("--°C".into(), |v| format!("{}°C", (v + 500) / 1000));
                push_part(&mut out, |s| s.push_str(&temp));
            }
            if cpu_clock {
                let freqs = self.cpufreqs.get(Instant::now(), || {
                    cpufreq_paths(Path::new("/sys/devices/system/cpu"))
                });
                let mut max_khz = 0_u64;
                for path in freqs.iter() {
                    if let Some(khz) = numeric(path, &mut self.buf) {
                        max_khz = max_khz.max(khz);
                    }
                }
                let clock = if max_khz > 0 {
                    format!("{}MHz", max_khz / 1000)
                } else {
                    "--MHz".into()
                };
                push_part(&mut out, |s| s.push_str(&clock));
            }
            emit(Metric::Cpu, if out.is_empty() { "--".into() } else { out });
        } else {
            self.ticks = None;
        }

        if config.wants(Metric::GameProc) {
            let val = pid
                .and_then(|pid| self.sample_proc(config, pid, sys_ticks))
                .unwrap_or_else(|| "--".into());
            emit(Metric::GameProc, val);
        } else {
            self.proc_prev = None;
        }

        if config.wants(Metric::Disk) {
            emit(Metric::Disk, self.sample_disk(config, pid));
        } else {
            self.io_prev = None;
        }

        if config.wants(Metric::Network) {
            emit(
                Metric::Network,
                self.sample_network(config).unwrap_or_else(|| "--".into()),
            );
        } else {
            self.network.previous.clear();
        }
    }

    fn sample_proc(
        &mut self,
        config: &Config,
        pid: u32,
        sys_ticks: Option<(u64, u64)>,
    ) -> Option<String> {
        let want_cpu = config.wants_field(Metric::GameProc, "cpu");
        let want_ram = config.wants_field(Metric::GameProc, "ram");
        let want_threads = config.wants_field(Metric::GameProc, "threads");
        let want_uptime = config.wants_field(Metric::GameProc, "uptime");
        if !want_cpu && !want_ram && !want_threads && !want_uptime {
            return None;
        }
        self.path_buf.clear();
        let _ = write!(&mut self.path_buf, "/proc/{pid}/stat");
        read_into(&self.path_buf, &mut self.buf)?;
        let rest = self.buf.rsplit_once(')')?.1;
        let mut cols = rest.split_ascii_whitespace();
        let _state = cols.next()?;
        let utime = cols.nth(10)?.parse::<u64>().ok()?;
        let stime = cols.next()?.parse::<u64>().ok()?;
        let threads = cols.nth(4)?.parse::<u64>().ok()?;
        let starttime = cols.nth(1)?.parse::<u64>().ok()?;
        let rss_pages = cols.nth(1)?.parse::<u64>().ok()?;

        let mut out = String::new();
        if want_cpu {
            let proc_ticks = utime.saturating_add(stime);
            let cpu_str = match (self.proc_prev, sys_ticks) {
                (Some((prev_pid, prev_p, prev_s)), Some((cur_s, _))) if prev_pid == pid => {
                    let ds = cur_s.saturating_sub(prev_s);
                    if ds > 0 {
                        format!(
                            "{:.0}%",
                            100. * proc_ticks.saturating_sub(prev_p) as f64 / ds as f64
                        )
                    } else {
                        "--%".into()
                    }
                }
                _ => "--%".into(),
            };
            if let Some((cur_s, _)) = sys_ticks {
                self.proc_prev = Some((pid, proc_ticks, cur_s));
            }
            push_part(&mut out, |s| s.push_str(&cpu_str));
        } else {
            self.proc_prev = None;
        }
        if want_ram {
            let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
            let rss_gib = (rss_pages * page_size) as f64 / 1073741824.;
            push_part(&mut out, |s| {
                let _ = write!(s, "{rss_gib:.1} GiB");
            });
        }
        if want_threads {
            push_part(&mut out, |s| {
                let _ = write!(s, "{threads}T");
            });
        }
        if want_uptime
            && read_into("/proc/uptime", &mut self.buf).is_some()
            && let Some(sys_up) = self
                .buf
                .split_ascii_whitespace()
                .next()
                .and_then(|v| v.parse::<f64>().ok())
        {
            let clk_tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
            let proc_up = (sys_up as u64).saturating_sub(starttime / clk_tck);
            push_part(&mut out, |s| s.push_str(&format_uptime(proc_up)));
        }
        (!out.is_empty()).then_some(out)
    }

    fn sample_disk(&mut self, config: &Config, pid: Option<u32>) -> String {
        let want_read = config.wants_field(Metric::Disk, "read");
        let want_write = config.wants_field(Metric::Disk, "write");
        let want_temp = config.wants_field(Metric::Disk, "temp");
        let mut out = String::new();

        if (want_read || want_write)
            && let Some(pid) = pid
        {
            self.path_buf.clear();
            let _ = write!(&mut self.path_buf, "/proc/{pid}/io");
            if read_into(&self.path_buf, &mut self.buf).is_some() {
                let (mut r_bytes, mut w_bytes) = (None, None);
                for line in self.buf.lines() {
                    let mut cols = line.split_ascii_whitespace();
                    match cols.next() {
                        Some("read_bytes:") => {
                            r_bytes = cols.next().and_then(|v| v.parse::<u64>().ok())
                        }
                        Some("write_bytes:") => {
                            w_bytes = cols.next().and_then(|v| v.parse::<u64>().ok())
                        }
                        _ => {}
                    }
                }
                if let (Some(rb), Some(wb)) = (r_bytes, w_bytes) {
                    let now = Instant::now();
                    if let Some((prev_pid, prev_t, prev_r, prev_w)) = self.io_prev
                        && prev_pid == pid
                    {
                        let dt = now.duration_since(prev_t).as_secs_f64();
                        if dt > 0.1 {
                            if want_read {
                                let rr = rb.saturating_sub(prev_r) as f64 / dt;
                                push_part(&mut out, |s| {
                                    let _ = write!(s, "R {}", format_rate(rr));
                                });
                            }
                            if want_write {
                                let wr = wb.saturating_sub(prev_w) as f64 / dt;
                                push_part(&mut out, |s| {
                                    let _ = write!(s, "W {}", format_rate(wr));
                                });
                            }
                        }
                    }
                    self.io_prev = Some((pid, now, rb, wb));
                }
            }
        } else {
            self.io_prev = None;
        }

        if want_temp {
            let now = Instant::now();
            let sensors = self
                .sensors
                .get(now, || Sensors::discover(Path::new("/sys/class/hwmon")));
            if let Some(max_temp) = self.drive_temp.get(&sensors.nvmes, now) {
                push_part(&mut out, |s| {
                    let _ = write!(s, "{}°C", (max_temp + 500) / 1000);
                });
            }
        }

        if out.is_empty() { "--".into() } else { out }
    }

    fn sample_network(&mut self, config: &Config) -> Option<String> {
        let want_rx = config.wants_field(Metric::Network, "rx");
        let want_tx = config.wants_field(Metric::Network, "tx");
        if !want_rx && !want_tx {
            self.network.previous.clear();
            return None;
        }
        let nics = self.nics.get(Instant::now(), || {
            physical_nics(Path::new("/sys/class/net"))
        });
        read_into("/proc/net/dev", &mut self.buf)?;
        let (rx_rate, tx_rate) = self.network.rates(&self.buf, nics, Instant::now())?;
        let mut out = String::new();
        if want_rx {
            push_part(&mut out, |s| {
                let _ = write!(s, "↓ {}", format_rate(rx_rate));
            });
        }
        if want_tx {
            push_part(&mut out, |s| {
                let _ = write!(s, "↑ {}", format_rate(tx_rate));
            });
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DEVICE_RESCAN, Discovery, DriveTemp, GpuSnapshot, NVML_REPLY_TIMEOUT, NVML_RETRY, Network,
        NvmlClient, Sensors, System, cpufreq_paths, fixture::Tmp, physical_nics, worker_command,
    };
    use std::{
        fs, io,
        process::{Child, Command, Stdio},
        time::{Duration, Instant},
    };

    #[test]
    fn a_blocked_drive_never_delays_or_multiplies_reads() {
        let tmp = Tmp::new();
        tmp.write("a", "41000\n");
        tmp.write("b", "52000\n");
        let fifo = tmp.path().join("fifo");
        let name = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let settle = |t: &mut DriveTemp, paths: &[_], now| {
            for _ in 0..500 {
                t.get(paths, now);
                if t.reading.is_none() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            t.get(paths, now)
        };
        let good = [tmp.path().join("a"), tmp.path().join("b")];
        let start = Instant::now();
        let mut temp = DriveTemp::default();
        assert_eq!(settle(&mut temp, &good, start), Some(52000));
        assert!(temp.reading.is_none(), "not due again yet");

        // Opening a FIFO without a writer blocks, like a drive that does not answer.
        let blocked = [fifo.clone()];
        let due = start + DriveTemp::INTERVAL;
        assert_eq!(temp.get(&blocked, due), Some(52000), "last value stays");
        temp.forget();
        let late = due + DriveTemp::MAX_AGE;
        assert_eq!(temp.get(&good, late), None);
        assert_eq!(
            temp.get(&good, late),
            None,
            "still waiting on the same read"
        );
        assert!(start.elapsed() < Duration::from_secs(2));

        // Once the drive answers, reading resumes.
        fs::write(&fifo, "60000\n").unwrap();
        assert_eq!(settle(&mut temp, &good, late), Some(52000));
    }

    #[test]
    fn nvml_requests_name_the_hidden_fields() {
        let mut client = NvmlClient::default();
        client.skip = 42;
        // Reports the request back as the utilisation.
        let echo = "while read -r skip; do echo \"$skip - - - - - - - -\"; done";
        let start = Instant::now();
        let mut util = None;
        while util.is_none() && start.elapsed() < Duration::from_secs(5) {
            util = client.sample_with(true, worker(echo)).and_then(|s| s.util);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(util, Some(42));
    }

    fn worker(script: &str) -> impl FnOnce() -> io::Result<Child> {
        move || {
            Command::new("sh")
                .args(["-c", script])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
        }
    }

    #[test]
    fn partial_results_survive_missing_utilisation_and_process_only_is_labelled() {
        let config = crate::config::Config::default();
        let snap = GpuSnapshot {
            temp: Some(61),
            sm_clock: Some(1800),
            ..GpuSnapshot::default()
        };
        assert_eq!(
            snap.format_gpu(&config).as_deref(),
            Some("—  61°C  1800MHz  —")
        );
        let proc_only = GpuSnapshot {
            util: Some(12),
            util_process_only: true,
            ..snap
        };
        assert_eq!(
            proc_only.format_gpu(&config).as_deref(),
            Some("12% proc  61°C  1800MHz  —")
        );
        // Nothing known at all stays "--" (None) rather than a row of dashes or zeros.
        assert_eq!(GpuSnapshot::default().format_gpu(&config), None);
        assert_eq!(GpuSnapshot::default().format_vram(&config), None);
        let vram = GpuSnapshot {
            vram_used: Some(1 << 30),
            vram_total: Some(8 << 30),
            ..GpuSnapshot::default()
        };
        assert_eq!(vram.format_vram(&config).as_deref(), Some("1.0 / 8.0 GiB"));
        let used_only = GpuSnapshot {
            vram_used: Some(1 << 30),
            ..GpuSnapshot::default()
        };
        assert_eq!(
            used_only.format_vram(&config),
            None,
            "half a pair is not VRAM"
        );
    }

    #[test]
    fn nvml_worker_selection_is_passed_as_a_pci_argument() {
        let args = |pci: Option<&str>| -> Vec<String> {
            worker_command("true".into(), pci)
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(args(None), ["--nvml"]);
        assert_eq!(args(Some("0000:01:00.0")), ["--nvml", "0000:01:00.0"]);
    }

    #[test]
    fn nvml_keeps_one_request_in_flight_and_reads_replies() {
        let mut client = NvmlClient::default();
        let echo =
            "while read -r _; do echo '40 5 61 1800 9000 120000 33 1073741824 8589934592'; done";
        assert!(client.sample_with(true, worker(echo)).is_none());
        let first = client.pending.expect("request written");
        let deadline = Instant::now() + Duration::from_secs(5);
        let snapshot = loop {
            if let Some(snapshot) = client.sample_with(true, worker(echo)) {
                break snapshot;
            }
            assert!(Instant::now() < deadline, "worker reply never arrived");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(snapshot.util, Some(40));
        assert_eq!(snapshot.vram_total, Some(8589934592));
        assert!(client.pending.is_some_and(|next| next >= first));
        client.stop();
    }

    #[test]
    fn nvml_never_queues_behind_a_silent_worker_and_replaces_it() {
        let mut client = NvmlClient::default();
        // Reads nothing and answers nothing, like a worker stuck inside the driver.
        let silent = "exec sleep 30";
        assert!(client.sample_with(true, worker(silent)).is_none());
        let sent = client.pending.expect("first request written");
        for _ in 0..3 {
            assert!(client.sample_with(true, worker(silent)).is_none());
            assert_eq!(
                client.pending,
                Some(sent),
                "no second request while one is pending"
            );
        }
        client.pending = Some(Instant::now() - NVML_REPLY_TIMEOUT - Duration::from_millis(1));
        let started = Instant::now();
        assert!(client.sample_with(true, worker(silent)).is_none());
        assert!(client.child.is_none(), "hung worker dropped");
        assert!(client.pending.is_none());
        assert!(client.retry.unwrap() >= started + NVML_RETRY);
        client.sample_with(true, || panic!("timeout must delay retry"));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "reaping must not block"
        );
    }

    #[test]
    fn nvml_resume_after_normal_stop() {
        let mut client = NvmlClient::default();
        let answer =
            "while read -r _; do echo '40 5 61 1800 9000 120000 33 1073741824 8589934592'; done";
        let deadline = Instant::now() + Duration::from_secs(5);
        while client.sample_with(true, worker(answer)).is_none() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        client.sample_with(false, worker(answer));
        client.sample_with(true, worker(answer));
        assert!(
            client.pending.is_some(),
            "a healthy restart inherited the retry delay"
        );
    }

    #[test]
    fn nvml_failed_launch_and_unexpected_exit_back_off_from_failure() {
        let mut client = NvmlClient::default();
        let before = Instant::now();
        client.sample_with(true, || Err(io::Error::other("launch failed")));
        assert!(client.retry.unwrap() >= before + NVML_RETRY);
        client.sample_with(true, || panic!("premature retry after failed launch"));
        client.retry = Some(Instant::now());
        client.sample_with(true, worker("exec sleep 30"));
        assert!(client.retry.is_none());
        let child = client.child.as_mut().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        let before_exit = Instant::now();
        client.sample_with(true, || panic!("premature retry after exit"));
        assert!(client.retry.unwrap() >= before_exit + NVML_RETRY);
        assert!(client.child.is_none());
        client.sample_with(true, || panic!("backoff lost"));
    }

    #[test]
    fn sensor_cache_discovers_added_and_removed_devices_after_expiry() {
        let tmp = Tmp::new();
        let mut cache = Discovery::default();
        let now = Instant::now();
        let discover = || Sensors::discover(tmp.path());
        assert!(cache.get(now, discover).cpu.is_none());
        tmp.write("hwmon0/name", "k10temp\n");
        tmp.write("hwmon1/name", "nvme\n");
        tmp.write("hwmon2/name", "amdgpu\n");
        assert!(
            cache
                .get(now + Duration::from_secs(1), || panic!("rescan too early"))
                .nvmes
                .is_empty()
        );
        let found = cache.get(now + DEVICE_RESCAN, discover);
        assert_eq!(found.cpu, Some(tmp.path().join("hwmon0/temp1_input")));
        assert_eq!(found.nvmes, [tmp.path().join("hwmon1/temp1_input")]);
        fs::remove_dir_all(tmp.path().join("hwmon1")).unwrap();
        assert!(
            cache
                .get(now + DEVICE_RESCAN * 2, discover)
                .nvmes
                .is_empty()
        );
    }

    #[test]
    fn clock_policies_are_deduplicated_and_nic_refresh_drops_unplugged_devices() {
        let tmp = Tmp::new();
        tmp.write("cpufreq/policy0/scaling_cur_freq", "3400000\n");
        tmp.symlink("../cpufreq/policy0", "cpu0/cpufreq");
        tmp.symlink("../cpufreq/policy0", "cpu1/cpufreq");
        tmp.write("cpuX/cpufreq/scaling_cur_freq", "9999999\n");
        tmp.write("net/eth0/device", "");
        tmp.write("net/vpn0/statistics", "");
        let start = Instant::now();
        let mut sys = System::default();
        let freqs = || cpufreq_paths(tmp.path());
        let nics = || physical_nics(&tmp.path().join("net"));
        assert_eq!(sys.cpufreqs.get(start, freqs).len(), 1);
        assert_eq!(sys.nics.get(start, nics), &["eth0"]);
        tmp.write("cpufreq/policy2/scaling_cur_freq", "4300000\n");
        fs::remove_dir_all(tmp.path().join("net/eth0")).unwrap();
        tmp.write("net/wlan0/device", "");
        assert_eq!(sys.cpufreqs.get(start + DEVICE_RESCAN, freqs).len(), 2);
        assert_eq!(sys.nics.get(start + DEVICE_RESCAN, nics), &["wlan0"]);
        sys.release();
        assert!(sys.cpufreqs.0.is_none() && sys.nics.0.is_none());
        fs::remove_dir_all(tmp.path().join("cpufreq")).unwrap();
        tmp.write("cpu2/cpufreq/scaling_cur_freq", "4300000\n");
        assert_eq!(freqs(), [tmp.path().join("cpu2/cpufreq/scaling_cur_freq")]);
    }

    #[test]
    fn per_nic_rates_dont_spike_on_hotplug_or_wrap() {
        let mut net = Network::default();
        let start = Instant::now();
        let names = ["eth0".to_owned(), "wlan0".to_owned()];
        let mut sample = |t: u64, eth: u64, wlan: Option<u64>| {
            let line =
                |iface: &str, rx: u64| format!(" {iface}: {rx} 0 0 0 0 0 0 0 {} 0\n", rx * 2);
            let mut text = format!(
                "rx\ntx\n{}{}{}",
                line("lo", t * 1000),
                line("vpn0", t * 1000),
                line("eth0", eth)
            );
            if let Some(rx) = wlan {
                text.push_str(&line("wlan0", rx));
            }
            net.rates(&text, &names, start + Duration::from_secs(t))
        };
        assert_eq!(sample(0, 100, None), None);
        assert_eq!(sample(1, 120, Some(10_000)), Some((20., 40.)));
        assert_eq!(sample(2, 125, Some(10_010)), Some((15., 30.)));
        assert_eq!(sample(3, 150, None), Some((25., 50.)));
        assert_eq!(sample(4, 152, Some(30_000)), Some((2., 4.)));
        assert_eq!(sample(5, 2, Some(30_001)), Some((1., 2.)));
        assert_eq!(sample(6, 3, Some(30_002)), Some((2., 4.)));
    }
}
