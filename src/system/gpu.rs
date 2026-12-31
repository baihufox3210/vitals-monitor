//! Multi-vendor GPU discovery and sampling.
//!
//! * Discovery walks `/sys/class/drm` once (bounded) and identifies PCI-addressed display devices
//!   from the PCI device's `uevent`. It never opens a device node or calls a driver, so it does
//!   not wake sleeping GPUs.
//! * NVIDIA is sampled by the NVML worker process (see `system.rs`), selected by PCI bus id.
//! * AMD (amdgpu) uses documented sysfs: `gpu_busy_percent`, `mem_info_vram_*`, hwmon, `pp_dpm_*`.
//! * Intel (i915/xe) uses documented clocks and hwmon, plus process-only render activity from
//!   fdinfo. Device-wide busy and VRAM figures have no unprivileged interface, so they stay unset.
//!
//! Sysfs reads of a GPU can block inside the driver (resets, power transitions), so AMD/Intel are
//! sampled on a helper thread that the GTK thread never waits for.

use super::{DEVICE_RESCAN, Discovery, GpuSnapshot, NvmlClient, fdinfo::RenderUsage};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant},
};

const MAX_DRM_ENTRIES: usize = 128;
const MAX_HWMON_ENTRIES: usize = 16;
const SYSFS_READ_LIMIT: u64 = 4096;
const REPLY_TIMEOUT: Duration = Duration::from_secs(4);
const RETRY: Duration = Duration::from_secs(15);
/// Live sampler threads allowed process-wide (healthy, stopping and wedged together).
const MAX_LIVE_SAMPLERS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuVendor {
    Nvidia,
    Amd,
    Intel,
}

impl GpuVendor {
    fn from_pci(id: u32) -> Option<Self> {
        match id {
            0x10de => Some(Self::Nvidia),
            0x1002 => Some(Self::Amd),
            0x8086 => Some(Self::Intel),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Nvidia => "NVIDIA",
            Self::Amd => "AMD",
            Self::Intel => "Intel",
        }
    }
}

/// What a settings UI shows and stores. `id` is the stable value to persist.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GpuChoice {
    /// `pci:<domain>:<bus>:<device>.<function>`, lowercase. Stable across reboots and renumbering.
    pub id: String,
    pub name: String,
    pub vendor: GpuVendor,
    pub pci: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuDevice {
    pub choice: GpuChoice,
    #[allow(dead_code)] // diagnostic; asserted by tests
    pub driver: String,
    /// `/sys/class/drm/cardN/device` (or the render node's when there is no card node).
    dev_dir: PathBuf,
    card_dir: Option<PathBuf>,
    /// DRM node names (`card0`, `renderD128`) used to attribute fdinfo to this device.
    nodes: Vec<String>,
}

/// Filesystem roots, injectable so tests can use fixtures instead of the real `/sys` and `/proc`.
#[derive(Clone, Debug)]
pub struct Roots {
    pub drm: PathBuf,
    pub proc: PathBuf,
    pub pci_ids: Vec<PathBuf>,
}

impl Default for Roots {
    fn default() -> Self {
        Self {
            drm: "/sys/class/drm".into(),
            proc: "/proc".into(),
            pci_ids: vec![
                "/usr/share/hwdata/pci.ids".into(),
                "/usr/share/misc/pci.ids".into(),
            ],
        }
    }
}

fn read_small(path: impl AsRef<Path>) -> Option<String> {
    let mut text = String::new();
    File::open(path)
        .ok()?
        .take(SYSFS_READ_LIMIT)
        .read_to_string(&mut text)
        .ok()?;
    Some(text.trim().to_owned())
}

fn read_int(path: impl AsRef<Path>) -> Option<i64> {
    read_small(path)?.parse().ok()
}

fn read_uint(path: impl AsRef<Path>) -> Option<u64> {
    read_small(path)?.parse().ok()
}

fn uevent_value<'a>(uevent: &'a str, key: &str) -> Option<&'a str> {
    uevent
        .lines()
        .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
}

/// Accepts `pci:0000:01:00.0`, a bare address, any case.
pub fn parse_id(id: &str) -> Option<String> {
    let id = id.trim().to_ascii_lowercase();
    let pci = id.strip_prefix("pci:").unwrap_or(&id);
    let ok = (7..=16).contains(&pci.len())
        && pci.contains(':')
        && pci.matches('.').count() == 1
        && pci
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'.');
    ok.then(|| pci.to_owned())
}

pub fn discover(roots: &Roots, with_names: bool) -> Vec<GpuDevice> {
    let Ok(entries) = fs::read_dir(&roots.drm) else {
        return Vec::new();
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let mut found: BTreeMap<String, GpuDevice> = BTreeMap::new();
    for entry in entries.flatten().take(MAX_DRM_ENTRIES) {
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_card = name.strip_prefix("card").is_some_and(digits);
        let is_render = name.strip_prefix("renderD").is_some_and(digits);
        if !is_card && !is_render {
            continue;
        }
        let dir = entry.path();
        let dev_dir = dir.join("device");
        let Some(uevent) = read_small(dev_dir.join("uevent")) else {
            continue;
        };
        let Some(pci) = uevent_value(&uevent, "PCI_SLOT_NAME").and_then(parse_id) else {
            continue;
        };
        let class = uevent_value(&uevent, "PCI_CLASS")
            .and_then(|c| u32::from_str_radix(c, 16).ok())
            .unwrap_or(0);
        let Some((vendor_id, device_id)) = uevent_value(&uevent, "PCI_ID")
            .and_then(|v| v.split_once(':'))
            .and_then(|(v, d)| {
                Some((
                    u32::from_str_radix(v, 16).ok()?,
                    u32::from_str_radix(d, 16).ok()?,
                ))
            })
        else {
            continue;
        };
        // Display controllers only (class 0x03xxxx).
        if class >> 16 != 0x03 {
            continue;
        }
        let Some(vendor) = GpuVendor::from_pci(vendor_id) else {
            continue;
        };
        let device = found.entry(pci.clone()).or_insert_with(|| GpuDevice {
            choice: GpuChoice {
                id: format!("pci:{pci}"),
                name: String::new(),
                vendor,
                pci: pci.clone(),
            },
            driver: uevent_value(&uevent, "DRIVER")
                .unwrap_or_default()
                .to_owned(),
            dev_dir: dev_dir.clone(),
            card_dir: None,
            nodes: Vec::new(),
        });
        if is_card {
            device.dev_dir = dev_dir;
            device.card_dir = Some(dir);
        }
        device.nodes.push(name);
        if with_names && device.choice.name.is_empty() {
            device.choice.name = friendly_name(roots, vendor, vendor_id, device_id, &pci);
        }
    }
    let mut devices: Vec<_> = found.into_values().collect();
    for d in &mut devices {
        d.nodes.sort();
        if d.choice.name.is_empty() {
            d.choice.name = format!("{} GPU {}", d.choice.vendor.label(), d.choice.pci);
        }
    }
    devices
}

fn friendly_name(roots: &Roots, vendor: GpuVendor, vid: u32, did: u32, pci: &str) -> String {
    let Some(raw) = roots
        .pci_ids
        .iter()
        .find_map(|p| pci_ids_lookup(p, vid, did))
    else {
        return format!("{} GPU {pci}", vendor.label());
    };
    // "AD102 [GeForce RTX 4090]" -> "GeForce RTX 4090"
    let model = raw
        .rfind('[')
        .and_then(|s| raw[s + 1..].strip_suffix(']').map(str::trim))
        .filter(|m| !m.is_empty())
        .unwrap_or(raw.as_str());
    if model
        .to_ascii_lowercase()
        .starts_with(&vendor.label().to_ascii_lowercase())
    {
        model.to_owned()
    } else {
        format!("{} {model}", vendor.label())
    }
}

fn pci_ids_lookup(path: &Path, vid: u32, did: u32) -> Option<String> {
    let reader = BufReader::new(File::open(path).ok()?);
    let (vendor_key, device_key) = (format!("{vid:04x}"), format!("{did:04x}"));
    let mut in_vendor = false;
    for line in reader.lines().map_while(Result::ok) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("\t") {
            if in_vendor
                && !rest.starts_with('\t')
                && let Some(name) = rest
                    .strip_prefix(device_key.as_str())
                    .and_then(|n| n.strip_prefix("  "))
            {
                return Some(name.trim().to_owned());
            }
        } else if in_vendor {
            return None;
        } else {
            in_vendor = line
                .get(..4)
                .is_some_and(|k| k.eq_ignore_ascii_case(&vendor_key))
                && line[4..].starts_with("  ");
        }
    }
    None
}

/// Selectable GPUs, ordered by PCI address. Cheap and never touches the GPUs themselves.
#[allow(dead_code)] // integration API for the settings phase
pub fn gpu_devices() -> Vec<GpuChoice> {
    discover(&Roots::default(), true)
        .into_iter()
        .map(|d| d.choice)
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// NVML. `pci: None` is the legacy "device index 0".
    Nvml {
        pci: Option<String>,
        dev_dir: Option<PathBuf>,
    },
    Sysfs(Arc<GpuDevice>),
    /// Selection that matches no present device. Reported as unavailable, never as another GPU.
    Missing,
}

pub fn resolve(selection: Option<&str>, devices: &[GpuDevice]) -> Target {
    let Some(selection) = selection else {
        // Automatic: keep the long-standing NVIDIA index 0 behaviour whenever NVIDIA is present or
        // nothing is discoverable; otherwise prefer AMD, then Intel.
        let pick = |v| devices.iter().find(|d| d.choice.vendor == v);
        return match (
            pick(GpuVendor::Nvidia),
            pick(GpuVendor::Amd).or(pick(GpuVendor::Intel)),
        ) {
            (None, Some(d)) => Target::Sysfs(Arc::new(d.clone())),
            _ => Target::Nvml {
                pci: None,
                dev_dir: None,
            },
        };
    };
    let Some(pci) = parse_id(selection) else {
        return Target::Missing;
    };
    match devices.iter().find(|d| d.choice.pci == pci) {
        Some(d) if d.choice.vendor == GpuVendor::Nvidia => Target::Nvml {
            pci: Some(pci),
            dev_dir: Some(d.dev_dir.clone()),
        },
        Some(d) => Target::Sysfs(Arc::new(d.clone())),
        // Sysfs unreadable (sandbox): only NVML can still address a device by PCI id.
        None if devices.is_empty() => Target::Nvml {
            pci: Some(pci),
            dev_dir: None,
        },
        None => Target::Missing,
    }
}

/// True while the kernel has the device runtime-suspended; reading it would wake the GPU.
pub fn runtime_suspended(dev_dir: &Path) -> bool {
    read_small(dev_dir.join("power/runtime_status")).is_some_and(|s| s == "suspended")
}

// ---------------------------------------------------------------------------------------------
// hwmon helpers shared by the AMD and Intel readers
// ---------------------------------------------------------------------------------------------

fn find_hwmon(dev_dir: &Path) -> Option<PathBuf> {
    fs::read_dir(dev_dir.join("hwmon"))
        .ok()?
        .flatten()
        .take(MAX_HWMON_ENTRIES)
        .filter(|e| e.file_name().to_string_lossy().starts_with("hwmon"))
        .map(|e| e.path())
        .min()
}

// A driver rebind can renumber hwmon without changing the PCI address or DRM node.
#[derive(Default)]
struct Hwmon {
    path: Option<PathBuf>,
    rescan_at: Option<Instant>,
}

impl Hwmon {
    fn refresh(&mut self, dev: &Path, now: Instant) -> bool {
        if self.rescan_at.is_some_and(|at| now < at) {
            return false;
        }
        self.rescan_at = Some(now + DEVICE_RESCAN);
        let path = find_hwmon(dev);
        if self.path == path {
            return false;
        }
        self.path = path;
        true
    }
}

/// Degrees Celsius from the die/package sensor, ignoring memory and junction when possible.
fn hwmon_temp(hwmon: &Path) -> Option<u64> {
    let mut fallback = None;
    for i in 1..=6 {
        let Some(v) = read_int(hwmon.join(format!("temp{i}_input"))).filter(|v| *v > 0) else {
            continue;
        };
        let c = (v as u64 + 500) / 1000;
        match read_small(hwmon.join(format!("temp{i}_label"))).as_deref() {
            Some("edge" | "pkg" | "gpu") => return Some(c),
            _ => {
                fallback.get_or_insert(c);
            }
        }
    }
    fallback
}

/// Reported power in milliwatts. hwmon power is in microwatts.
fn hwmon_power_mw(hwmon: &Path) -> Option<u64> {
    ["power1_average", "power1_input"]
        .iter()
        .find_map(|n| read_uint(hwmon.join(n)))
        .map(|uw| uw / 1000)
}

fn nonzero_mhz(mhz: Option<u64>) -> Option<u64> {
    mhz.filter(|m| *m > 0)
}

// ---------------------------------------------------------------------------------------------
// Readers
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Request {
    pub pid: Option<u32>,
    /// Changes when the tracked process is replaced, even if its PID was recycled.
    pub generation: u64,
    /// Utilisation is shown, so the (more expensive) fdinfo scan is worthwhile.
    pub want_util: bool,
    /// Fields nobody shows ([`skip`]); readers leave them unset. Zero reads everything.
    pub skip: u8,
}

/// Bits for the readings to leave out of a sample.
pub mod skip {
    use crate::config::{Config, Metric};

    pub const UTIL: u8 = 1;
    pub const TEMP: u8 = 2;
    pub const CORE_CLOCK: u8 = 4;
    pub const MEM_CLOCK: u8 = 8;
    pub const POWER: u8 = 16;
    pub const FAN: u8 = 32;
    pub const VRAM: u8 = 64;

    pub fn unused(config: &Config) -> u8 {
        [
            (UTIL, Metric::Gpu, "util"),
            (TEMP, Metric::Gpu, "temp"),
            (CORE_CLOCK, Metric::Gpu, "clock"),
            (POWER, Metric::Gpu, "power"),
            (FAN, Metric::Gpu, "fan"),
            (VRAM, Metric::Vram, "used"),
            (MEM_CLOCK, Metric::Vram, "clock"),
        ]
        .into_iter()
        .filter(|(_, metric, field)| !config.wants_field(*metric, field))
        .fold(0, |bits, (bit, ..)| bits | bit)
    }
}

type ReadFn = Box<dyn FnMut(&Request) -> GpuSnapshot + Send>;

struct Amd {
    dev: PathBuf,
    hwmon: Hwmon,
}

impl Amd {
    fn new(dev: &GpuDevice) -> Self {
        Self {
            hwmon: Hwmon::default(),
            dev: dev.dev_dir.clone(),
        }
    }

    fn read(&mut self, req: &Request) -> GpuSnapshot {
        let want = |field| req.skip & field == 0;
        if runtime_suspended(&self.dev) {
            return GpuSnapshot::default();
        }
        self.hwmon.refresh(&self.dev, Instant::now());
        let hwmon = self.hwmon.path.as_deref();
        let hz_to_mhz = |name: &str| {
            nonzero_mhz(read_uint(hwmon?.join(name)).map(|hz| (hz + 500_000) / 1_000_000))
        };
        let dpm = |name: &str| nonzero_mhz(current_dpm_mhz(&self.dev.join(name)));
        let vram = want(skip::VRAM)
            .then(|| {
                read_uint(self.dev.join("mem_info_vram_used"))
                    .zip(read_uint(self.dev.join("mem_info_vram_total")))
            })
            .flatten()
            .filter(|(used, total)| *total > 0 && used <= total);
        let fan = hwmon.filter(|_| want(skip::FAN)).and_then(|h| {
            let pwm = read_uint(h.join("pwm1"))?;
            let max = read_uint(h.join("pwm1_max"))
                .filter(|m| *m > 0)
                .unwrap_or(255);
            Some((pwm * 100 / max).min(100))
        });
        GpuSnapshot {
            util: want(skip::UTIL)
                .then(|| read_uint(self.dev.join("gpu_busy_percent")))
                .flatten()
                .map(|u| u.min(100)),
            temp: hwmon.filter(|_| want(skip::TEMP)).and_then(hwmon_temp),
            sm_clock: want(skip::CORE_CLOCK)
                .then(|| hz_to_mhz("freq1_input").or_else(|| dpm("pp_dpm_sclk")))
                .flatten(),
            mem_clock: want(skip::MEM_CLOCK)
                .then(|| hz_to_mhz("freq2_input").or_else(|| dpm("pp_dpm_mclk")))
                .flatten(),
            power_mw: hwmon.filter(|_| want(skip::POWER)).and_then(hwmon_power_mw),
            fan,
            vram_used: vram.map(|v| v.0),
            vram_total: vram.map(|v| v.1),
            util_process_only: false,
        }
    }
}

/// `pp_dpm_sclk`: lines like `1: 1800Mhz *`, the star marks the current level.
fn current_dpm_mhz(path: &Path) -> Option<u64> {
    read_small(path)?
        .lines()
        .find(|l| l.trim_end().ends_with('*'))?
        .split_once(':')?
        .1
        .trim()
        .trim_end_matches('*')
        .trim()
        .to_ascii_lowercase()
        .strip_suffix("mhz")?
        .trim()
        .parse()
        .ok()
}

struct Intel {
    dev: PathBuf,
    hwmon: Hwmon,
    freq_candidates: Vec<PathBuf>,
    freq_paths: Discovery<Vec<PathBuf>>,
    energy: Option<(Instant, u64)>,
    usage: RenderUsage,
    last_request: Option<Request>,
    proc_root: PathBuf,
}

impl Intel {
    fn new(dev: &GpuDevice, proc_root: &Path) -> Self {
        let card = dev.card_dir.as_deref();
        let on_card = |rel: &str| card.map(|c| c.join(rel));
        let candidates = [
            // Actual frequency first, requested frequency as the fallback while idle.
            on_card("gt/gt0/rps_act_freq_mhz"),
            on_card("gt_act_freq_mhz"),
            Some(dev.dev_dir.join("tile0/gt0/freq0/act_freq")),
            on_card("gt/gt0/rps_cur_freq_mhz"),
            on_card("gt_cur_freq_mhz"),
            Some(dev.dev_dir.join("tile0/gt0/freq0/cur_freq")),
        ];
        Self {
            hwmon: Hwmon::default(),
            freq_candidates: candidates.into_iter().flatten().collect(),
            freq_paths: Discovery::default(),
            dev: dev.dev_dir.clone(),
            energy: None,
            usage: RenderUsage::new(&dev.choice.pci, &dev.nodes),
            last_request: None,
            proc_root: proc_root.to_owned(),
        }
    }

    fn read(&mut self, req: &Request) -> GpuSnapshot {
        let want = |field| req.skip & field == 0;
        if runtime_suspended(&self.dev) {
            self.energy = None;
            self.last_request = None;
            return GpuSnapshot::default();
        }
        let now = Instant::now();
        if self.hwmon.refresh(&self.dev, now) || !want(skip::POWER) {
            self.energy = None;
        }
        let hwmon = self.hwmon.path.as_deref();
        let power_mw = hwmon.filter(|_| want(skip::POWER)).and_then(|h| {
            hwmon_power_mw(h).or_else(|| {
                // i915/xe expose cumulative energy in microjoules.
                let uj = read_uint(h.join("energy1_input"))?;
                let now = Instant::now();
                let prev = self.energy.replace((now, uj))?;
                let dt = now.duration_since(prev.0).as_secs_f64();
                (dt >= 0.2).then_some(())?;
                let delta = uj.checked_sub(prev.1)?;
                // µJ / s = µW, then to mW.
                Some((delta as f64 / dt / 1000.0).round() as u64)
            })
        });
        if self.last_request.replace(*req) != Some(*req) {
            // Do not compute a delta across a suspension, PID reuse or an interval
            // where fdinfo collection was disabled.
            self.usage.reset(None);
        }
        let util = req
            .pid
            .filter(|_| req.want_util)
            .and_then(|pid| self.usage.sample(&self.proc_root, pid, Instant::now()))
            .map(|p| p.round() as u64);
        GpuSnapshot {
            util,
            temp: hwmon.filter(|_| want(skip::TEMP)).and_then(hwmon_temp),
            sm_clock: want(skip::CORE_CLOCK)
                .then(|| {
                    self.freq_paths
                        .get(now, || {
                            self.freq_candidates
                                .iter()
                                .filter(|p| p.exists())
                                .cloned()
                                .collect()
                        })
                        .iter()
                        .find_map(|p| nonzero_mhz(read_uint(p)))
                })
                .flatten(),
            mem_clock: None,
            power_mw,
            fan: None,
            // Integrated GPUs use shared system memory and discrete Arc VRAM has no documented
            // unprivileged device-wide counter, so there is nothing truthful to report.
            vram_used: None,
            vram_total: None,
            util_process_only: util.is_some(),
        }
    }
}

fn make_reader(dev: Arc<GpuDevice>, roots: Arc<Roots>) -> ReadFn {
    match dev.choice.vendor {
        GpuVendor::Intel => {
            let mut intel = Intel::new(&dev, &roots.proc);
            Box::new(move |req| intel.read(req))
        }
        _ => {
            let mut amd = Amd::new(&dev);
            Box::new(move |req| amd.read(req))
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Off-thread sampling
// ---------------------------------------------------------------------------------------------

/// Counting limit on live sampler threads. A permit is taken before a thread is spawned and moves
/// into it, so it is released only when the thread exits, however it got detached (stop, timeout,
/// failed spawn or panic). A wedged driver call therefore cannot leak more than the cap, no
/// matter how often the HUD is toggled or the GPU switched.
struct Pool {
    live: AtomicUsize,
    max: usize,
}

impl Pool {
    const fn new(max: usize) -> Self {
        Self {
            live: AtomicUsize::new(0),
            max,
        }
    }

    fn try_acquire(&'static self) -> Option<Permit> {
        self.live
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < self.max).then_some(n + 1)
            })
            .ok()
            .map(|_| Permit(self))
    }
}

struct Permit(&'static Pool);

impl Drop for Permit {
    fn drop(&mut self) {
        self.0.live.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Shared by every client in the process, including several `System` instances.
static SAMPLERS: Pool = Pool::new(MAX_LIVE_SAMPLERS);

#[derive(Default)]
struct Shared {
    latest: Mutex<Option<(Instant, Request, GpuSnapshot)>>,
    busy: AtomicBool,
}

struct Worker {
    tx: Sender<Request>,
    shared: Arc<Shared>,
    pending: Option<Instant>,
}

pub struct SysfsClient {
    worker: Option<Worker>,
    retry: Option<Instant>,
    pool: &'static Pool,
}

impl Default for SysfsClient {
    fn default() -> Self {
        Self {
            worker: None,
            retry: None,
            pool: &SAMPLERS,
        }
    }
}

fn worker_loop(
    _permit: Permit,
    shared: Arc<Shared>,
    rx: Receiver<Request>,
    make: impl FnOnce() -> ReadFn,
) {
    let mut read = make();
    // Ends when the client drops its sender; a thread stuck inside `read` exits once it returns.
    while let Ok(req) = rx.recv() {
        let snap = read(&req);
        if let Ok(mut latest) = shared.latest.lock() {
            *latest = Some((Instant::now(), req, snap));
        }
        shared.busy.store(false, Ordering::Release);
    }
}

impl SysfsClient {
    pub fn sample(
        &mut self,
        active: bool,
        req: Request,
        make: impl FnOnce() -> ReadFn + Send + 'static,
    ) -> Option<GpuSnapshot> {
        if !active {
            self.stop();
            return None;
        }
        if self.worker.is_none()
            && self.retry.is_none_or(|t| Instant::now() >= t)
            && let Some(permit) = self.pool.try_acquire()
        {
            let (tx, rx) = mpsc::channel();
            let shared = Arc::new(Shared::default());
            let thread_shared = Arc::clone(&shared);
            // A failed spawn drops the closure, and with it the permit.
            let spawned = std::thread::Builder::new()
                .name("vitals-gpu".into())
                .spawn(move || worker_loop(permit, thread_shared, rx, make));
            if spawned.is_ok() {
                self.worker = Some(Worker {
                    tx,
                    shared,
                    pending: None,
                });
            } else {
                self.retry = Some(Instant::now() + RETRY);
            }
        }
        let worker = self.worker.as_mut()?;
        if worker.shared.busy.load(Ordering::Acquire) {
            if worker.pending.is_some_and(|t| t.elapsed() > REPLY_TIMEOUT) {
                self.abandon();
                return None;
            }
        } else {
            worker.shared.busy.store(true, Ordering::Release);
            worker.pending = Some(Instant::now());
            if worker.tx.send(req).is_err() {
                self.stop();
                return None;
            }
        }
        let latest = *worker.shared.latest.lock().ok()?;
        latest
            .filter(|(t, _, _)| t.elapsed() <= Duration::from_secs(5))
            .map(|(_, measured_for, mut snap)| {
                // A previous request can complete after a game switch. Temperatures,
                // clocks and device-wide load still apply to this GPU.
                if snap.util_process_only && measured_for != req {
                    snap.util = None;
                    snap.util_process_only = false;
                }
                snap
            })
    }

    /// The thread is stuck in a driver call: detach it and try a fresh one after a delay.
    fn abandon(&mut self) {
        self.stop();
        self.retry = Some(Instant::now() + RETRY);
    }

    pub fn stop(&mut self) {
        // Dropping the sender ends an idle thread; a busy one exits when its read returns. Either
        // way the thread keeps its permit until it is really gone.
        self.worker = None;
        self.retry = None;
    }
}

// ---------------------------------------------------------------------------------------------
// Selection and dispatch
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
pub struct GpuMonitor {
    selection: Option<String>,
    target: Option<Target>,
    rescan_at: Option<Instant>,
    roots: Arc<Roots>,
    nvml: NvmlClient,
    sysfs: SysfsClient,
}

impl GpuMonitor {
    #[cfg(test)]
    fn with_roots(roots: Roots) -> Self {
        Self {
            roots: Arc::new(roots),
            ..Self::default()
        }
    }

    /// `None`, empty or `"auto"` select automatically.
    pub fn set_selection(&mut self, selection: Option<&str>) {
        let normalized = selection
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
            .map(str::to_ascii_lowercase);
        if normalized != self.selection {
            self.selection = normalized;
            self.stop();
            self.target = None;
            self.rescan_at = None;
        }
    }

    pub fn stop(&mut self) {
        self.nvml.stop();
        self.sysfs.stop();
    }

    pub fn target(&mut self) -> &Target {
        // A hotplug can renumber DRM nodes or change the preferred automatic GPU.
        // Keep healthy readers alive (and failed ones backed off) if nothing moved.
        if self.target.is_none() || self.rescan_at.is_none_or(|t| Instant::now() >= t) {
            let devices = discover(&self.roots, false);
            let target = resolve(self.selection.as_deref(), &devices);
            self.rescan_at = Some(Instant::now() + DEVICE_RESCAN);
            if self.target.as_ref() != Some(&target) {
                self.stop();
                self.target = Some(target);
            }
        }
        self.target.as_ref().expect("resolved above")
    }

    pub fn sample(&mut self, active: bool, req: Request) -> Option<GpuSnapshot> {
        if !active {
            self.stop();
            return None;
        }
        match self.target().clone() {
            Target::Missing => None,
            Target::Nvml { pci, dev_dir } => {
                self.sysfs.stop();
                self.nvml.pci = pci;
                self.nvml.skip = req.skip;
                let awake = dev_dir.as_deref().is_none_or(|d| !runtime_suspended(d));
                self.nvml.sample(awake)
            }
            Target::Sysfs(dev) => {
                self.nvml.stop();
                let roots = Arc::clone(&self.roots);
                self.sysfs
                    .sample(true, req, move || make_reader(dev, roots))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::fixture::Tmp;

    fn card(tmp: &Tmp, name: &str, pci: &str, ids: &str, class: &str, driver: &str) {
        let driver_line = if driver.is_empty() {
            String::new()
        } else {
            format!("DRIVER={driver}\n")
        };
        tmp.write(
            &format!("drm/{name}/device/uevent"),
            &format!("{driver_line}PCI_CLASS={class}\nPCI_ID={ids}\nPCI_SLOT_NAME={pci}\n"),
        );
    }

    fn roots(tmp: &Tmp) -> Roots {
        Roots {
            drm: tmp.path().join("drm"),
            proc: tmp.path().join("proc"),
            pci_ids: vec![tmp.path().join("missing.ids"), tmp.path().join("pci.ids")],
        }
    }

    #[test]
    fn hidden_fields_are_not_read() {
        use crate::config::Config;
        let mut config = Config::parse(br#"{"timing_path":""}"#).unwrap();
        assert_eq!(skip::unused(&config), 0, "everything is on by default");
        for tile in &mut config.tiles {
            tile.enabled = tile.metric == crate::config::Metric::Gpu;
            for field in &mut tile.fields {
                field.enabled = field.id == "temp";
            }
        }
        let unused = skip::unused(&config);
        assert_eq!(unused, 127 - skip::TEMP);

        let tmp = Tmp::new();
        for (file, value) in [
            ("gpu_busy_percent", "50"),
            ("mem_info_vram_used", "1"),
            ("mem_info_vram_total", "2"),
            ("hwmon/hwmon0/temp1_input", "61000"),
            ("hwmon/hwmon0/power1_input", "90000000"),
            ("hwmon/hwmon0/freq1_input", "1800000000"),
            ("hwmon/hwmon0/freq2_input", "900000000"),
            ("hwmon/hwmon0/pwm1", "128"),
        ] {
            tmp.write(file, value);
        }
        let mut amd = Amd {
            dev: tmp.path().to_owned(),
            hwmon: Hwmon::default(),
        };
        let count = |s: GpuSnapshot| {
            [
                s.util,
                s.temp,
                s.sm_clock,
                s.mem_clock,
                s.power_mw,
                s.fan,
                s.vram_used,
            ]
            .iter()
            .flatten()
            .count()
        };
        assert_eq!(count(amd.read(&Request::default())), 7);
        let only = amd.read(&Request {
            skip: unused,
            ..Request::default()
        });
        assert_eq!((only.temp, count(only)), (Some(61), 1));
    }

    const PCI_IDS: &str = "# comment\n8086  Intel Corporation\n\t46a6  Alder Lake-P GT2 [Iris Xe Graphics]\n1002  Advanced Micro Devices, Inc. [AMD/ATI]\n\t744c  Navi 31 [Radeon RX 7900 XT/7900 XTX/7900 GRE/7900M]\n\t\t1002 0e3a  subsystem\n10de  NVIDIA Corporation\n\t2684  AD102 [GeForce RTX 4090]\n";

    fn multi_gpu() -> Tmp {
        let tmp = Tmp::new();
        tmp.write("pci.ids", PCI_IDS);
        card(&tmp, "card0", "0000:00:02.0", "8086:46A6", "30000", "i915");
        card(
            &tmp,
            "renderD128",
            "0000:00:02.0",
            "8086:46A6",
            "30000",
            "i915",
        );
        card(
            &tmp,
            "card1",
            "0000:03:00.0",
            "1002:744C",
            "30000",
            "amdgpu",
        );
        card(
            &tmp,
            "card2",
            "0000:01:00.0",
            "10DE:2684",
            "30000",
            "nvidia",
        );
        // Connectors, other classes, other vendors and non-PCI nodes are ignored.
        card(
            &tmp,
            "card1-DP-1",
            "0000:03:00.0",
            "1002:744C",
            "30000",
            "amdgpu",
        );
        card(&tmp, "card3", "0000:05:00.0", "1234:1111", "30000", "bochs");
        card(&tmp, "card4", "0000:06:00.0", "8086:1234", "20000", "e1000");
        tmp.write("drm/card5/device/uevent", "DRIVER=vkms\n");
        tmp
    }

    #[test]
    fn discovers_pci_devices_sorted_with_names_and_serializes() {
        let tmp = multi_gpu();
        let devices = discover(&roots(&tmp), true);
        let ids: Vec<_> = devices.iter().map(|d| d.choice.id.as_str()).collect();
        assert_eq!(
            ids,
            ["pci:0000:00:02.0", "pci:0000:01:00.0", "pci:0000:03:00.0"]
        );
        assert_eq!(devices[0].choice.name, "Intel Iris Xe Graphics");
        assert_eq!(devices[1].choice.name, "NVIDIA GeForce RTX 4090");
        assert_eq!(
            devices[2].choice.name,
            "AMD Radeon RX 7900 XT/7900 XTX/7900 GRE/7900M"
        );
        assert_eq!(devices[0].nodes, ["card0", "renderD128"]);
        assert_eq!(devices[0].driver, "i915");
        let json = serde_json::to_value(&devices[1].choice).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "id": "pci:0000:01:00.0",
                "name": "NVIDIA GeForce RTX 4090",
                "vendor": "nvidia",
                "pci": "0000:01:00.0"
            })
        );
        // Without a pci.ids database the name still identifies vendor and slot.
        let bare = discover(
            &Roots {
                pci_ids: vec![],
                ..roots(&tmp)
            },
            true,
        );
        assert_eq!(bare[2].choice.name, "AMD GPU 0000:03:00.0");
        assert!(
            discover(
                &Roots {
                    drm: tmp.path().join("nope"),
                    ..roots(&tmp)
                },
                true
            )
            .is_empty()
        );
    }

    #[test]
    fn parses_ids() {
        assert_eq!(
            parse_id("PCI:0000:0A:00.0").as_deref(),
            Some("0000:0a:00.0")
        );
        assert_eq!(parse_id(" 0000:01:00.0 ").as_deref(), Some("0000:01:00.0"));
        for bad in [
            "",
            "auto",
            "0",
            "pci:",
            "nvidia:0",
            "0000:01:00.0; rm",
            "0000:01:00:0",
        ] {
            assert_eq!(parse_id(bad), None, "{bad}");
        }
    }

    #[test]
    fn selection_resolves_by_pci_and_never_falls_back_to_another_gpu() {
        let tmp = multi_gpu();
        let devices = discover(&roots(&tmp), false);
        // Auto with NVIDIA present keeps NVML index 0.
        assert!(matches!(
            resolve(None, &devices),
            Target::Nvml { pci: None, .. }
        ));
        // No GPU discoverable: legacy NVML index 0.
        assert!(matches!(resolve(None, &[]), Target::Nvml { pci: None, .. }));
        // Auto without NVIDIA prefers AMD over Intel.
        let no_nv: Vec<_> = devices
            .iter()
            .filter(|d| d.choice.vendor != GpuVendor::Nvidia)
            .cloned()
            .collect();
        assert!(
            matches!(resolve(None, &no_nv), Target::Sysfs(d) if d.choice.vendor == GpuVendor::Amd)
        );
        match resolve(Some("pci:0000:01:00.0"), &devices) {
            Target::Nvml { pci, dev_dir } => {
                assert_eq!(pci.as_deref(), Some("0000:01:00.0"));
                assert!(dev_dir.is_some());
            }
            other => panic!("{other:?}"),
        }
        assert!(
            matches!(resolve(Some("0000:00:02.0"), &devices), Target::Sysfs(d) if d.choice.vendor == GpuVendor::Intel)
        );
        assert!(matches!(
            resolve(Some("pci:0000:09:00.0"), &devices),
            Target::Missing
        ));
        assert!(matches!(
            resolve(Some("garbage"), &devices),
            Target::Missing
        ));
        // Sysfs unavailable: an explicit id can still go to NVML.
        assert!(matches!(
            resolve(Some("pci:0000:09:00.0"), &[]),
            Target::Nvml { pci: Some(_), .. }
        ));
    }

    fn amd_fixture() -> (Tmp, GpuDevice) {
        let tmp = Tmp::new();
        card(
            &tmp,
            "card1",
            "0000:03:00.0",
            "1002:744C",
            "30000",
            "amdgpu",
        );
        let dev = "drm/card1/device/";
        tmp.write(&format!("{dev}gpu_busy_percent"), "37\n");
        tmp.write(&format!("{dev}mem_info_vram_used"), "2147483648\n");
        tmp.write(&format!("{dev}mem_info_vram_total"), "8589934592\n");
        tmp.write(&format!("{dev}mem_info_gtt_used"), "999\n");
        tmp.write(
            &format!("{dev}pp_dpm_sclk"),
            "0: 500Mhz\n1: 1800Mhz *\n2: 2500Mhz\n",
        );
        tmp.write(&format!("{dev}pp_dpm_mclk"), "0: 96Mhz\n1: 1249Mhz *\n");
        let hw = format!("{dev}hwmon/hwmon4/");
        tmp.write(&format!("{hw}temp1_input"), "61000\n");
        tmp.write(&format!("{hw}temp1_label"), "edge\n");
        tmp.write(&format!("{hw}temp2_input"), "88000\n");
        tmp.write(&format!("{hw}temp2_label"), "junction\n");
        tmp.write(&format!("{hw}power1_average"), "123456000\n");
        tmp.write(&format!("{hw}pwm1"), "128\n");
        tmp.write(&format!("{hw}pwm1_max"), "255\n");
        let devices = discover(&roots(&tmp), false);
        (tmp, devices.into_iter().next().unwrap())
    }

    #[test]
    fn amd_reads_documented_sysfs_in_existing_units() {
        let (_tmp, dev) = amd_fixture();
        let snap = Amd::new(&dev).read(&Request::default());
        assert_eq!(snap.util, Some(37));
        assert!(!snap.util_process_only);
        assert_eq!(snap.temp, Some(61), "edge, not junction");
        assert_eq!(snap.sm_clock, Some(1800));
        assert_eq!(snap.mem_clock, Some(1249));
        assert_eq!(snap.power_mw, Some(123456));
        assert_eq!(snap.fan, Some(50));
        assert_eq!(snap.vram_used, Some(2147483648));
        assert_eq!(snap.vram_total, Some(8589934592), "VRAM, never GTT");
    }

    #[test]
    fn amd_prefers_hwmon_clocks_and_reports_missing_as_unavailable() {
        let (tmp, dev) = amd_fixture();
        tmp.write("drm/card1/device/hwmon/hwmon4/freq1_input", "1750000000\n");
        tmp.write("drm/card1/device/hwmon/hwmon4/freq2_input", "0\n");
        let snap = Amd::new(&dev).read(&Request::default());
        assert_eq!(snap.sm_clock, Some(1750));
        assert_eq!(
            snap.mem_clock,
            Some(1249),
            "zero hwmon clock falls back to dpm"
        );

        let bare = Tmp::new();
        card(
            &bare,
            "card1",
            "0000:03:00.0",
            "1002:744C",
            "30000",
            "radeon",
        );
        let dev = discover(&roots(&bare), false).remove(0);
        let snap = Amd::new(&dev).read(&Request::default());
        assert_eq!(snap.util, None, "unsupported is not zero");
        assert_eq!(snap.vram_used, None);
        assert_eq!(snap.temp, None);
        assert_eq!(snap.power_mw, None);
        // Used without total is not a usable VRAM figure.
        bare.write("drm/card1/device/mem_info_vram_used", "5\n");
        assert_eq!(Amd::new(&dev).read(&Request::default()).vram_used, None);
    }

    #[test]
    fn suspended_gpus_are_not_read() {
        let (tmp, dev) = amd_fixture();
        tmp.write("drm/card1/device/power/runtime_status", "suspended\n");
        let snap = Amd::new(&dev).read(&Request::default());
        assert_eq!(snap.util, None);
        assert_eq!(snap.vram_total, None);
        tmp.write("drm/card1/device/power/runtime_status", "active\n");
        assert_eq!(Amd::new(&dev).read(&Request::default()).util, Some(37));
    }

    fn intel_fixture(driver: &str) -> (Tmp, GpuDevice) {
        let tmp = Tmp::new();
        card(&tmp, "card0", "0000:00:02.0", "8086:46A6", "30000", driver);
        card(
            &tmp,
            "renderD128",
            "0000:00:02.0",
            "8086:46A6",
            "30000",
            driver,
        );
        let hw = "drm/card0/device/hwmon/hwmon2/";
        tmp.write(&format!("{hw}temp1_input"), "47000\n");
        tmp.write(&format!("{hw}energy1_input"), "1000000\n");
        if driver == "xe" {
            tmp.write("drm/card0/device/tile0/gt0/freq0/act_freq", "0\n");
            tmp.write("drm/card0/device/tile0/gt0/freq0/cur_freq", "1250\n");
        } else {
            tmp.write("drm/card0/gt_act_freq_mhz", "1100\n");
            tmp.write("drm/card0/gt_cur_freq_mhz", "1200\n");
        }
        let dev = discover(&roots(&tmp), false).remove(0);
        (tmp, dev)
    }

    #[test]
    fn gpu_sensors_recover_when_paths_change_without_drm_renumbering() {
        let (tmp, dev) = amd_fixture();
        let mut amd = Amd::new(&dev);
        assert_eq!(amd.read(&Request::default()).temp, Some(61));
        fs::remove_dir_all(dev.dev_dir.join("hwmon/hwmon4")).unwrap();
        tmp.write("drm/card1/device/hwmon/hwmon9/temp1_input", "72000\n");
        amd.hwmon.rescan_at = Some(Instant::now());
        assert_eq!(amd.read(&Request::default()).temp, Some(72));

        let (tmp, dev) = intel_fixture("i915");
        let mut intel = Intel::new(&dev, &tmp.path().join("proc"));
        let req = Request::default();
        assert_eq!(intel.read(&req).temp, Some(47));
        assert!(intel.energy.is_some());
        fs::remove_dir_all(dev.dev_dir.join("hwmon/hwmon2")).unwrap();
        tmp.write("drm/card0/device/hwmon/hwmon9/temp1_input", "65000\n");
        tmp.write("drm/card0/device/hwmon/hwmon9/energy1_input", "5000000\n");
        tmp.write("drm/card0/gt/gt0/rps_act_freq_mhz", "1350\n");
        intel.hwmon.rescan_at = Some(Instant::now());
        intel.freq_paths.0.as_mut().unwrap().0 -= DEVICE_RESCAN;
        let snap = intel.read(&req);
        assert_eq!(snap.temp, Some(65));
        assert_eq!(snap.sm_clock, Some(1350));
        assert_eq!(
            snap.power_mw, None,
            "do not compare different sensor counters"
        );
        assert_eq!(intel.energy.unwrap().1, 5_000_000);
    }

    #[test]
    fn intel_reports_clocks_and_never_invents_vram_or_device_util() {
        for driver in ["i915", "xe"] {
            let (tmp, dev) = intel_fixture(driver);
            let mut intel = Intel::new(&dev, &tmp.path().join("proc"));
            let snap = intel.read(&Request::default());
            assert_eq!(
                snap.sm_clock,
                Some(if driver == "xe" { 1250 } else { 1100 })
            );
            assert_eq!(snap.temp, Some(47));
            assert_eq!(
                snap.util, None,
                "no game pid, so no process-only figure either"
            );
            assert!(!snap.util_process_only);
            assert_eq!(
                (snap.vram_used, snap.vram_total, snap.mem_clock, snap.fan),
                (None, None, None, None)
            );
            assert_eq!(snap.power_mw, None, "first energy sample has no delta");
        }
    }

    #[test]
    fn intel_power_prefers_direct_reading_then_energy_delta() {
        let (tmp, dev) = intel_fixture("i915");
        let hw = "drm/card0/device/hwmon/hwmon2/";
        tmp.write(&format!("{hw}power1_input"), "9500000\n");
        let mut intel = Intel::new(&dev, &tmp.path().join("proc"));
        assert_eq!(intel.read(&Request::default()).power_mw, Some(9500));
        fs::remove_file(tmp.path().join(hw).join("power1_input")).unwrap();
        intel.energy = Some((Instant::now() - Duration::from_secs(2), 1_000_000));
        tmp.write(&format!("{hw}energy1_input"), "7000000\n");
        // 6 J over ~2 s is ~3 W.
        let mw = intel.read(&Request::default()).power_mw.unwrap();
        assert!((2900..=3100).contains(&mw), "{mw}");
    }

    #[test]
    fn intel_process_only_util_comes_from_the_game_fdinfo() {
        let (tmp, dev) = intel_fixture("i915");
        tmp.symlink("/dev/dri/renderD128", "proc/77/fd/4");
        let fdinfo = |ns: u64| {
            format!(
                "drm-driver: i915\ndrm-client-id: 5\ndrm-pdev: 0000:00:02.0\ndrm-engine-render: {ns} ns\n"
            )
        };
        tmp.write("proc/77/fdinfo/4", &fdinfo(0));
        let mut intel = Intel::new(&dev, &tmp.path().join("proc"));
        let req = Request {
            pid: Some(77),
            want_util: true,
            ..Request::default()
        };
        assert_eq!(intel.read(&req).util, None);
        tmp.write("proc/77/fdinfo/4", &fdinfo(40_000_000));
        intel.usage.prev_at = Some(Instant::now() - Duration::from_millis(400));
        let snap = intel.read(&req);
        assert_eq!(snap.util, Some(10));
        assert!(snap.util_process_only);
        // A PID can be reused. A new generation starts with a new counter baseline,
        // even inside the sampling throttle interval.
        let req = Request {
            generation: 1,
            ..req
        };
        assert_eq!(intel.read(&req).util, None);
        tmp.write("proc/77/fdinfo/4", &fdinfo(80_000_000));
        intel.usage.prev_at = Some(Instant::now() - Duration::from_millis(400));
        assert_eq!(intel.read(&req).util, Some(10));
        // Utilisation hidden: no fdinfo work and no figure.
        let snap = intel.read(&Request {
            want_util: false,
            ..req
        });
        assert_eq!(snap.util, None);
        assert!(!snap.util_process_only);
        assert_eq!(intel.read(&req).util, None);
    }

    #[test]
    fn in_flight_process_load_is_discarded_without_losing_device_metrics() {
        let pool = pool(1);
        let mut client = client_in(pool);
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let make = move || -> ReadFn {
            let mut first = true;
            Box::new(move |_| {
                if !std::mem::take(&mut first) {
                    let _ = release_rx.recv();
                }
                GpuSnapshot {
                    util: Some(53),
                    util_process_only: true,
                    temp: Some(47),
                    ..GpuSnapshot::default()
                }
            })
        };
        let old = Request {
            pid: Some(77),
            generation: 1,
            want_util: true,
            skip: 0,
        };
        client.sample(true, old, make);
        let never_spawn = || -> ReadFn { panic!("reader unexpectedly restarted") };
        wait_for("no process sample", || {
            client
                .sample(true, old, never_spawn)
                .is_some_and(|s| s.util == Some(53))
        });
        for req in [
            Request {
                pid: Some(88),
                ..old
            },
            Request {
                generation: 2,
                ..old
            },
            Request {
                want_util: false,
                ..old
            },
            Request { pid: None, ..old },
        ] {
            let snap = client.sample(true, req, never_spawn).unwrap();
            assert_eq!(snap.util, None);
            assert!(!snap.util_process_only);
            assert_eq!(snap.temp, Some(47));
        }
        drop(release_tx);
        client.stop();
        wait_for("worker was not released", || {
            pool.live.load(Ordering::Acquire) == 0
        });
    }

    #[test]
    fn sysfs_client_samples_off_thread_and_stops_cleanly() {
        let mut client = SysfsClient::default();
        let make = || -> ReadFn {
            Box::new(|req| GpuSnapshot {
                util: req.pid.map(u64::from),
                ..GpuSnapshot::default()
            })
        };
        let req = Request {
            pid: Some(12),
            want_util: true,
            ..Request::default()
        };
        let deadline = Instant::now() + Duration::from_secs(5);
        let snap = loop {
            if let Some(s) = client.sample(true, req, make) {
                break s;
            }
            assert!(Instant::now() < deadline, "reply never arrived");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(snap.util, Some(12));
        assert!(client.sample(false, req, make).is_none());
        assert!(client.worker.is_none());
    }

    #[test]
    fn sysfs_client_abandons_a_wedged_reader_without_blocking() {
        let pool = pool(4);
        let mut client = client_in(pool);
        let (release_tx, wedged) = wedged();
        let req = Request::default();
        let started = Instant::now();
        assert!(client.sample(true, req, wedged).is_none());
        assert_eq!(pool.live.load(Ordering::Acquire), 1);
        for _ in 0..3 {
            assert!(
                client
                    .sample(true, req, || -> ReadFn { unreachable!() })
                    .is_none()
            );
        }
        client.worker.as_mut().unwrap().pending =
            Some(Instant::now() - REPLY_TIMEOUT - Duration::from_millis(1));
        assert!(
            client
                .sample(true, req, || -> ReadFn { unreachable!() })
                .is_none()
        );
        assert!(client.worker.is_none(), "wedged reader detached");
        assert!(client.retry.is_some());
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(pool.live.load(Ordering::Acquire), 1, "held while wedged");
        drop(release_tx);
        // The detached thread exits once the call returns and releases its permit.
        wait_for("detached thread never exited", || {
            pool.live.load(Ordering::Acquire) == 0
        });
    }

    fn pool(max: usize) -> &'static Pool {
        Box::leak(Box::new(Pool::new(max)))
    }

    fn client_in(pool: &'static Pool) -> SysfsClient {
        SysfsClient {
            pool,
            ..SysfsClient::default()
        }
    }

    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn wedged() -> (mpsc::Sender<()>, impl FnOnce() -> ReadFn + Send + 'static) {
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let make = move || -> ReadFn {
            Box::new(move |_| {
                let _ = release_rx.recv();
                GpuSnapshot::default()
            })
        };
        (release_tx, make)
    }

    #[test]
    fn permits_are_capped_and_released_on_drop() {
        let pool = pool(2);
        let a = pool.try_acquire().unwrap();
        let _b = pool.try_acquire().unwrap();
        assert!(pool.try_acquire().is_none());
        drop(a);
        assert!(pool.try_acquire().is_some());
    }

    #[test]
    fn stopping_a_wedged_worker_does_not_bypass_the_cap() {
        let pool = pool(2);
        let req = Request::default();
        let mut releases = Vec::new();
        // Repeated enable/disable (or GPU switch) while every reader is stuck.
        for _ in 0..6 {
            let mut client = client_in(pool);
            let (release, make) = wedged();
            client.sample(true, req, make);
            client.sample(false, req, || -> ReadFn { unreachable!() });
            releases.push(release);
        }
        wait_for("cap never reached", || {
            pool.live.load(Ordering::Acquire) == 2
        });
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(pool.live.load(Ordering::Acquire), 2, "never above the cap");
        // Once the stuck calls return, slots free up and sampling works again.
        releases.clear();
        wait_for("threads never exited", || {
            pool.live.load(Ordering::Acquire) == 0
        });
        let mut client = client_in(pool);
        let make = || -> ReadFn { Box::new(|_| GpuSnapshot::default()) };
        wait_for("no reply after recovery", || {
            client.sample(true, req, make).is_some()
        });
    }

    #[test]
    fn healthy_stop_releases_the_permit() {
        let pool = pool(1);
        let mut client = client_in(pool);
        let make = || -> ReadFn { Box::new(|_| GpuSnapshot::default()) };
        wait_for("no reply", || {
            client.sample(true, Request::default(), make).is_some()
        });
        assert_eq!(pool.live.load(Ordering::Acquire), 1);
        client.stop();
        wait_for("permit not released", || {
            pool.live.load(Ordering::Acquire) == 0
        });
        wait_for("no reply after restart", || {
            client.sample(true, Request::default(), make).is_some()
        });
    }

    #[test]
    fn monitor_dispatches_by_selection_and_reports_missing_as_unavailable() {
        let (tmp, _) = amd_fixture();
        let mut monitor = GpuMonitor::with_roots(roots(&tmp));
        monitor.set_selection(Some("pci:0000:03:00.0"));
        let deadline = Instant::now() + Duration::from_secs(5);
        let snap = loop {
            if let Some(s) = monitor.sample(true, Request::default()) {
                break s;
            }
            assert!(Instant::now() < deadline, "reply never arrived");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(snap.vram_total, Some(8589934592));
        // Changing selection to an absent device yields nothing rather than this GPU.
        monitor.set_selection(Some("pci:0000:09:00.0"));
        assert!(monitor.sample(true, Request::default()).is_none());
        assert!(matches!(monitor.target(), Target::Missing));
        // "auto" and empty normalise to the same automatic selection.
        monitor.set_selection(Some(" Auto "));
        assert_eq!(monitor.selection, None);
        // Inactive tiles stop all work.
        assert!(monitor.sample(false, Request::default()).is_none());
        assert!(monitor.sysfs.worker.is_none());
        monitor.stop();
    }

    #[test]
    fn rescan_follows_drm_renumbering_and_keeps_an_unchanged_target() {
        let tmp = multi_gpu();
        let mut monitor = GpuMonitor::with_roots(roots(&tmp));
        monitor.set_selection(Some("pci:0000:03:00.0"));
        let Target::Sysfs(first) = monitor.target().clone() else {
            panic!("missing AMD GPU")
        };
        monitor.rescan_at = None;
        assert!(matches!(monitor.target(), Target::Sysfs(d) if Arc::ptr_eq(&first,d)));
        fs::rename(tmp.path().join("drm/card1"), tmp.path().join("drm/card7")).unwrap();
        monitor.rescan_at = None;
        assert!(matches!(monitor.target(), Target::Sysfs(d) if d.nodes == ["card7"]));
        fs::remove_dir_all(tmp.path().join("drm/card7")).unwrap();
        monitor.rescan_at = None;
        assert!(matches!(monitor.target(), Target::Missing));
        card(
            &tmp,
            "card8",
            "0000:03:00.0",
            "1002:744C",
            "30000",
            "amdgpu",
        );
        monitor.rescan_at = None;
        assert!(matches!(monitor.target(), Target::Sysfs(d) if d.nodes == ["card8"]));
    }

    #[test]
    fn pci_ids_lookup_stays_inside_the_vendor_block() {
        let tmp = Tmp::new();
        tmp.write("pci.ids", PCI_IDS);
        let path = tmp.path().join("pci.ids");
        assert_eq!(
            pci_ids_lookup(&path, 0x10de, 0x2684).as_deref(),
            Some("AD102 [GeForce RTX 4090]")
        );
        // 2684 does not exist under Intel and must not match NVIDIA's entry.
        assert_eq!(pci_ids_lookup(&path, 0x8086, 0x2684), None);
        assert_eq!(
            pci_ids_lookup(&path, 0x1002, 0x0e3a),
            None,
            "subsystem lines are not devices"
        );
    }
}
