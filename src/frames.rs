use std::{
    collections::VecDeque,
    fmt::Write as _,
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
    time::{Duration, Instant, SystemTime},
};

const TAIL: u64 = 16 * 1024;
const MAX_READ: u64 = 128 * 1024;

#[derive(Default, Clone, Copy, Debug)]
pub struct Frames {
    pub render: f64,
    pub generated: Option<f64>,
    pub average_ms: f64,
    pub peak_ms: f64,
    pub batch_peak_ms: Option<f64>,
    pub p50_ms: Option<f64>,
    pub p95_ms: Option<f64>,
    pub low_1pct_fps: Option<f64>,
    pub sr_ms: Option<f64>,
    pub fg_ms: Option<f64>,
    pub fg_factor: Option<u8>,
    pub sr_res: Option<(u32, u32)>,
    pub out_res: Option<(u32, u32)>,
}

#[derive(Clone, Copy, Debug)]
struct FrameSample {
    t: f64,
    dt: f64,
    generated: u8,
    sr_ms: f32,
    fg_ms: f32,
}

#[derive(Clone, Copy, Debug)]
struct SecondSummary {
    render: f64,
    generated: Option<f64>,
    average_ms: f64,
    p50_ms: Option<f64>,
    p95_ms: Option<f64>,
    peak_ms: f64,
    sr_ms: Option<f64>,
    fg_ms: Option<f64>,
    fg_factor: Option<u8>,
}

#[derive(Default)]
pub struct FrameTail {
    file: Option<File>,
    id: (u64, u64),
    offset: u64,
    partial: Vec<u8>,
    discard: bool,
    samples: VecDeque<FrameSample>,
    saw_frame_row: bool,
    summary: Option<SecondSummary>,
    sr_res: Option<(u32, u32)>,
    out_res: Option<(u32, u32)>,
    bytes: Vec<u8>,
    scratch: Vec<f64>,
    health: TailHealth,
    /// Whether rows read from now on are also kept as raw values for a recording.
    collect: bool,
    /// When collection began, while no file had been opened yet. A file created after that is new
    /// in its entirety; one that was already there is history.
    collect_since: Option<SystemTime>,
    /// Raw frame times (ms) first read by the latest `sample`; empty unless `collect` is on.
    fresh: Vec<f64>,
}

/// The most raw frame times one `sample` keeps; a read is at most `MAX_READ` bytes, so this is
/// only a guard against a pathological file.
const MAX_FRESH: usize = 8192;

/// Why the last sample produced nothing. Kept for the diagnostics view; it costs one assignment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Fault {
    #[default]
    NoData,
    Missing,
    Unreadable,
    /// Not written for this long.
    Stale(Duration),
}

#[derive(Clone, Copy, Debug, Default)]
pub struct TailHealth {
    pub fault: Fault,
    pub last_ok: Option<Instant>,
    /// Whether the last sample returned frame data.
    pub ok: bool,
}

fn parse_res(token: &str) -> Option<(u32, u32)> {
    let (w, h) = token.split_once('x')?;
    let w = w.parse::<u32>().ok().filter(|&v| v > 0)?;
    let h = h.parse::<u32>().ok().filter(|&v| v > 0)?;
    Some((w, h))
}

type Resolution = Option<(u32, u32)>;

fn parse_context(line: &str) -> Option<(Resolution, Resolution)> {
    if !line.starts_with("# context ") {
        return None;
    }
    let mut cols = line.split_ascii_whitespace();
    let mut sr_res = None;
    let mut out_res = None;
    while let Some(tok) = cols.next() {
        if tok == "sr" {
            sr_res = cols.next().and_then(parse_res);
            if cols.next() == Some("->") {
                out_res = cols.next().and_then(parse_res);
            }
            break;
        }
    }
    Some((sr_res, out_res))
}

fn parse_second(line: &str) -> Option<SecondSummary> {
    let mut cols = line.split_ascii_whitespace();
    if cols.next()? != "#" || cols.next()? != "second" {
        return None;
    }
    cols.next()?.parse::<u64>().ok()?;

    let mut fps = None;
    let mut dt_avg = None;
    let mut dt_p50 = None;
    let mut dt_p95 = None;
    let mut dt_max = None;
    let mut sr_avg = None;
    let mut fg_avg = None;
    let mut generated_factor = None;

    let parse_f = |tok: Option<&str>| {
        tok.and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.)
    };

    while let Some(key) = cols.next() {
        match key {
            "fps" => fps = parse_f(cols.next()),
            "dt" => {
                dt_avg = parse_f(cols.next());
                dt_p50 = parse_f(cols.next());
                dt_p95 = parse_f(cols.next());
                dt_max = parse_f(cols.next());
            }
            "sr" => {
                sr_avg = parse_f(cols.next());
                let _ = (cols.next(), cols.next(), cols.next());
            }
            "fg" => {
                fg_avg = parse_f(cols.next());
                let _ = (cols.next(), cols.next(), cols.next());
            }
            "n" => {
                generated_factor = cols
                    .next()
                    .and_then(|v| v.parse::<u8>().ok())
                    .filter(|n| (1..=5).contains(n));
            }
            _ => {}
        }
    }

    let render = fps.or_else(|| dt_avg.map(|avg| 1000. / avg))?;
    let average_ms = dt_avg.unwrap_or(1000. / render);
    let peak_ms = dt_max.unwrap_or(average_ms).max(average_ms);
    let generated = generated_factor.map(|n| render * (1. + f64::from(n)));
    Some(SecondSummary {
        render,
        generated,
        average_ms,
        p50_ms: dt_p50,
        p95_ms: dt_p95,
        peak_ms,
        sr_ms: sr_avg,
        fg_ms: fg_avg,
        fg_factor: generated_factor.map(|n| n + 1),
    })
}

impl FrameTail {
    pub fn health(&self) -> TailHealth {
        self.health
    }

    /// Starts or stops keeping raw frame times for a recording. Rows already read, and rows of a
    /// file that was already there when it was first opened, are history and never reported;
    /// call `sample` first so rows that arrived before the recording are consumed unkept.
    pub fn collect_raw(&mut self, on: bool) {
        self.collect = on;
        self.collect_since = (on && self.file.is_none()).then(SystemTime::now);
        self.fresh.clear();
        if !on {
            self.fresh = Vec::new();
        }
    }

    /// Raw frame times (ms) that the latest `sample` read for the first time.
    pub fn new_frame_times(&self) -> &[f64] {
        &self.fresh
    }

    pub fn sample(&mut self, path: &Path) -> Option<Frames> {
        self.fresh.clear();
        self.health.fault = Fault::NoData;
        let frames = self.read(path);
        self.health.ok = frames.is_some();
        if frames
            .is_some_and(|sample| self.health.last_ok.is_none() || sample.batch_peak_ms.is_some())
        {
            self.health.last_ok = Some(Instant::now());
        }
        frames
    }

    fn fail<T>(&mut self, fault: Fault) -> Option<T> {
        self.health.fault = fault;
        None
    }

    fn read(&mut self, path: &Path) -> Option<Frames> {
        let meta = match fs::metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return self.fail(Fault::Missing);
            }
            Err(_) => return self.fail(Fault::Unreadable),
        };
        if !meta.is_file() {
            return self.fail(Fault::Unreadable);
        }
        let id = (meta.dev(), meta.ino());
        let mut keep = self.collect;
        if self.file.is_none()
            || self.id != id
            || meta.len() < self.offset
            || meta.len().saturating_sub(self.offset) > MAX_READ
        {
            // The path can be replaced after the initial check. Opening it non-blocking keeps
            // a FIFO from stalling the HUD before we can inspect the opened descriptor.
            let Ok(mut file) = File::options()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(path)
            else {
                return self.fail(Fault::Unreadable);
            };
            if !file.metadata().is_ok_and(|m| m.is_file()) {
                return self.fail(Fault::Unreadable);
            }
            // A file followed before is read from where it was left, so what comes now is new. The
            // first look at an existing file is history, unless it was created after collection
            // began (a filesystem without creation times counts it as history).
            keep &= self.file.is_some()
                || self
                    .collect_since
                    .zip(meta.created().ok())
                    .is_some_and(|(since, created)| created >= since);
            self.collect_since = None;
            self.offset = meta.len().saturating_sub(TAIL);
            if file.seek(SeekFrom::Start(self.offset)).is_err() {
                return self.fail(Fault::Unreadable);
            }
            self.discard = self.offset > 0;
            self.samples.clear();
            self.saw_frame_row = false;
            self.summary = None;
            self.sr_res = None;
            self.out_res = None;
            self.partial.clear();
            self.id = id;
            self.file = Some(file);
        }
        let Ok(modified) = meta.modified() else {
            return self.fail(Fault::Unreadable);
        };
        let idle = SystemTime::now()
            .duration_since(modified)
            .unwrap_or_default();
        if idle > Duration::from_secs(3) {
            self.samples.clear();
            self.saw_frame_row = false;
            self.summary = None;
            return self.fail(Fault::Stale(idle));
        }
        self.bytes.clear();
        self.bytes.append(&mut self.partial);
        let Some(file) = self.file.as_mut() else {
            return self.fail(Fault::Unreadable);
        };
        let Ok(count) = file.take(MAX_READ).read_to_end(&mut self.bytes) else {
            return self.fail(Fault::Unreadable);
        };
        self.offset += count as u64;
        let mut batch_peak: Option<f64> = None;
        let mut summary_peak: Option<f64> = None;
        let mut lines = self.bytes.split_inclusive(|b| *b == b'\n');
        for line in &mut lines {
            if !line.ends_with(b"\n") {
                self.partial.extend_from_slice(line);
                break;
            }
            if std::mem::take(&mut self.discard) {
                continue;
            }
            let Ok(line) = std::str::from_utf8(line) else {
                continue;
            };
            if line.contains("==== session") {
                self.samples.clear();
                self.saw_frame_row = false;
                self.summary = None;
                self.sr_res = None;
                self.out_res = None;
                batch_peak = None;
                summary_peak = None;
                continue;
            }
            if line.starts_with("# cap:") {
                self.samples.clear();
                self.saw_frame_row = false;
                batch_peak = None;
                continue;
            }
            if let Some((sr_res, out_res)) = parse_context(line) {
                if sr_res.is_some() {
                    self.sr_res = sr_res;
                }
                if out_res.is_some() {
                    self.out_res = out_res;
                }
                continue;
            }
            if let Some(summary) = parse_second(line) {
                if !self.saw_frame_row {
                    self.samples.clear();
                    batch_peak = None;
                }
                self.saw_frame_row = false;
                self.summary = Some(summary);
                summary_peak = Some(summary.peak_ms);
                continue;
            }
            let mut cols = line.split_ascii_whitespace();
            if cols.next().and_then(|n| n.parse::<u64>().ok()).is_none() {
                continue;
            }
            let Some(t) = cols
                .next()
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|v| v.is_finite())
            else {
                continue;
            };
            let Some(dt) = cols
                .next()
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v > 0.)
            else {
                continue;
            };
            let sr_ms = cols
                .next()
                .and_then(|v| v.parse::<f32>().ok())
                .filter(|v| v.is_finite() && *v > 0.)
                .unwrap_or(0.);
            let fg_ms = cols
                .next()
                .and_then(|v| v.parse::<f32>().ok())
                .filter(|v| v.is_finite() && *v > 0.)
                .unwrap_or(0.);
            let generated = cols
                .next()
                .and_then(|v| v.parse::<u8>().ok())
                .filter(|n| *n <= 5)
                .unwrap_or(0);
            if self.samples.back().is_some_and(|s| s.t > t) {
                self.samples.clear();
                batch_peak = None;
            }
            self.saw_frame_row = true;
            if keep && self.fresh.len() < MAX_FRESH {
                self.fresh.push(dt);
            }
            self.samples.push_back(FrameSample {
                t,
                dt,
                generated,
                sr_ms,
                fg_ms,
            });
            while self.samples.len() > 4096 || self.samples.front().is_some_and(|s| s.t < t - 1000.)
            {
                self.samples.pop_front();
            }
            batch_peak = Some(batch_peak.map_or(dt, |p| p.max(dt)));
        }
        if self.partial.len() > TAIL as usize {
            self.partial.clear();
            self.discard = true;
        }
        if self.bytes.capacity() > (TAIL as usize) * 2 {
            self.bytes.clear();
            self.bytes.shrink_to(TAIL as usize);
        }

        if !self.samples.is_empty() {
            let mut sum = 0.0_f64;
            let mut peak = 0.0_f64;
            let mut gen_sum = 0_u32;
            let mut max_n = 0_u8;
            let mut sr_sum = 0.0_f64;
            let mut sr_cnt = 0_u32;
            let mut fg_sum = 0.0_f64;
            let mut fg_cnt = 0_u32;
            self.scratch.clear();
            for s in &self.samples {
                sum += s.dt;
                peak = peak.max(s.dt);
                gen_sum += u32::from(s.generated);
                max_n = max_n.max(s.generated);
                if s.sr_ms > 0. {
                    sr_sum += f64::from(s.sr_ms);
                    sr_cnt += 1;
                }
                if s.fg_ms > 0. {
                    fg_sum += f64::from(s.fg_ms);
                    fg_cnt += 1;
                }
                self.scratch.push(s.dt);
            }
            if sum > 0. {
                let count = self.samples.len() as f64;
                self.scratch.sort_by(f64::total_cmp);
                let len = self.scratch.len();
                let p50_ms = Some(self.scratch[len / 2]);
                let p95_ms = Some(self.scratch[(len * 95 / 100).min(len - 1)]);
                let p99_ms = self.scratch[(len * 99 / 100).min(len - 1)];
                return Some(Frames {
                    render: 1000. * count / sum,
                    generated: (gen_sum > 0).then(|| 1000. * (count + f64::from(gen_sum)) / sum),
                    average_ms: sum / count,
                    peak_ms: peak,
                    batch_peak_ms: batch_peak,
                    p50_ms,
                    p95_ms,
                    low_1pct_fps: (p99_ms > 0.).then_some(1000. / p99_ms),
                    sr_ms: (sr_cnt > 0).then(|| sr_sum / f64::from(sr_cnt)),
                    fg_ms: (fg_cnt > 0).then(|| fg_sum / f64::from(fg_cnt)),
                    fg_factor: (max_n > 0).then(|| max_n + 1),
                    sr_res: self.sr_res,
                    out_res: self.out_res,
                });
            }
        }

        self.summary.map(|summary| Frames {
            render: summary.render,
            generated: summary.generated,
            average_ms: summary.average_ms,
            peak_ms: summary.peak_ms,
            batch_peak_ms: summary_peak,
            p50_ms: summary.p50_ms,
            p95_ms: summary.p95_ms,
            low_1pct_fps: (summary.peak_ms > 0.).then_some(1000. / summary.peak_ms),
            sr_ms: summary.sr_ms,
            fg_ms: summary.fg_ms,
            fg_factor: summary.fg_factor,
            sr_res: self.sr_res,
            out_res: self.out_res,
        })
    }
}

const PROC: &str = "/proc";
const CMDLINE_LIMIT: u64 = 4096;
const ENVIRON_LIMIT: u64 = 64 * 1024;

/// Wine/Proton runtime processes with Windows-form names that are never the game.
const WINE_RUNTIME: &[&str] = &[
    "conhost.exe",
    "explorer.exe",
    "plugplay.exe",
    "rpcss.exe",
    "rundll32.exe",
    "services.exe",
    "start.exe",
    "steam.exe",
    "svchost.exe",
    "tabtip.exe",
    "wineboot.exe",
    "winedevice.exe",
    "winemenubuilder.exe",
    "xalia.exe",
];
/// Native runtime processes that inherit a Steam launch's environment.
const STEAM_RUNTIME: &[&str] = &[
    "bash",
    "bwrap",
    "pressure-vessel-adverb",
    "pressure-vessel-wrap",
    "proton",
    "pv-bwrap",
    "python3",
    "reaper",
    "sh",
    "srt-bwrap",
    "steam",
    "steam-runtime-launcher-service",
    "wine",
    "wine-preloader",
    "wine64",
    "wine64-preloader",
    "wineserver",
];

/// PID plus start time, so a reused PID never matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Identity {
    pid: u32,
    start: u64,
}

/// A tracked game process: its identity, executable basename and Steam app ID (0 when unknown).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Game {
    process: Identity,
    pub exe: String,
    pub steam_app_id: u32,
}

impl Game {
    pub fn pid(&self) -> u32 {
        self.process.pid
    }

    /// Stable for this process only: a reused PID has a different start time.
    pub fn key(&self) -> String {
        format!("{}:{}", self.process.pid, self.process.start)
    }
}

/// A live same-user `reaper SteamLaunch AppId=N` process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Launch {
    reaper: Identity,
    app: u64,
}

#[derive(Clone, Copy, Debug)]
struct Candidate {
    process: Identity,
    rss: u64,
    windows: bool,
    launch: Option<Launch>,
}

impl Candidate {
    /// Steam-launched first, then larger resident set, then the lower PID.
    fn rank(&self) -> (bool, u64, std::cmp::Reverse<u32>) {
        (
            self.launch.is_some(),
            self.rss,
            std::cmp::Reverse(self.process.pid),
        )
    }
}

#[derive(Default)]
pub struct GameProbe {
    pid: Option<u32>,
    path: String,
    buf: Vec<u8>,
    /// Empty means the real `/proc`; tests point this at a synthetic tree.
    root: String,
    detected: Option<Candidate>,
}

fn argv0(cmdline: &[u8]) -> &[u8] {
    cmdline.split(|b| *b == 0).next().unwrap_or_default()
}

fn basename(path: &[u8]) -> &[u8] {
    path.rsplit(|b| *b == b'/' || *b == b'\\')
        .next()
        .unwrap_or_default()
}

/// Wine sets a Windows process's argv0 to its Windows path, e.g. `Z:\games\Game.exe`.
fn is_windows_exe(path: &[u8]) -> bool {
    path.len() >= 8
        && path[0].is_ascii_alphabetic()
        && path[1..3] == *b":\\"
        && path[path.len() - 4..].eq_ignore_ascii_case(b".exe")
}

/// The app ID of a `reaper SteamLaunch AppId=N -- ...` command line.
fn launch_app(cmdline: &[u8]) -> Option<u64> {
    let mut args = cmdline.split(|b| *b == 0);
    if basename(args.next()?) != b"reaper" {
        return None;
    }
    let (mut steam, mut app) = (false, None);
    for arg in args.take_while(|arg| *arg != b"--") {
        if arg == b"SteamLaunch" {
            steam = true;
        } else if let Some(id) = arg.strip_prefix(b"AppId=") {
            app = std::str::from_utf8(id).ok()?.parse::<u64>().ok();
        }
    }
    app.filter(|id| steam && *id != 0)
}

fn environ_app(environ: &[u8]) -> Option<u64> {
    environ.split(|b| *b == 0).find_map(|entry| {
        let (key, value) = std::str::from_utf8(entry).ok()?.split_once('=')?;
        if key != "SteamAppId" && key != "STEAM_COMPAT_APP_ID" {
            return None;
        }
        value.parse::<u64>().ok().filter(|id| *id != 0)
    })
}

/// Start time (field 22) and resident pages (field 24) from `/proc/PID/stat`.
fn stat_fields(stat: &[u8]) -> Option<(u64, u64)> {
    let close = stat.iter().rposition(|b| *b == b')')?;
    let mut fields = std::str::from_utf8(&stat[close + 1..])
        .ok()?
        .split_ascii_whitespace();
    let start = fields.nth(19)?.parse().ok()?;
    let rss = fields.nth(1)?.parse().ok()?;
    Some((start, rss))
}

impl GameProbe {
    fn root(&self) -> &str {
        if self.root.is_empty() {
            PROC
        } else {
            &self.root
        }
    }

    fn read(&mut self, pid: u32, file: &str, limit: u64) -> bool {
        self.path.clear();
        let root = if self.root.is_empty() {
            PROC
        } else {
            self.root.as_str()
        };
        let _ = write!(&mut self.path, "{root}/{pid}/{file}");
        self.buf.clear();
        File::open(&self.path).is_ok_and(|f| f.take(limit).read_to_end(&mut self.buf).is_ok())
    }

    fn owned(&self, pid: u32) -> bool {
        fs::metadata(format!("{}/{pid}", self.root()))
            .is_ok_and(|meta| meta.uid() == unsafe { libc::geteuid() })
    }

    fn identity(&mut self, pid: u32) -> Option<(Identity, u64)> {
        if !self.read(pid, "stat", 1024) {
            return None;
        }
        let (start, rss) = stat_fields(&self.buf)?;
        Some((Identity { pid, start }, rss))
    }

    fn matches_pid(&mut self, pid: u32, target: &[u8]) -> bool {
        self.read(pid, "cmdline", CMDLINE_LIMIT)
            && basename(argv0(&self.buf)).eq_ignore_ascii_case(target)
    }

    /// Classifies the command line in `buf`: `Some(windows)` unless blacklisted or a runtime helper.
    fn screen(&self, blacklist: &[&str]) -> Option<bool> {
        let path = argv0(&self.buf);
        let name = std::str::from_utf8(basename(path)).ok()?;
        let windows = is_windows_exe(path);
        let runtime = if windows { WINE_RUNTIME } else { STEAM_RUNTIME };
        let excluded = blacklist
            .iter()
            .chain(runtime)
            .any(|b| name.eq_ignore_ascii_case(b));
        (!name.is_empty() && !excluded).then_some(windows)
    }

    fn launch_alive(&mut self, launch: Launch) -> bool {
        let pid = launch.reaper.pid;
        self.read(pid, "cmdline", CMDLINE_LIMIT)
            && launch_app(&self.buf) == Some(launch.app)
            && self.owned(pid)
            && self
                .identity(pid)
                .is_some_and(|(id, _)| id == launch.reaper)
    }

    fn evaluate(&mut self, pid: u32, windows: bool, launches: &[Launch]) -> Option<Candidate> {
        if !self.owned(pid) {
            return None;
        }
        let launch = if !launches.is_empty() && self.read(pid, "environ", ENVIRON_LIMIT) {
            environ_app(&self.buf).and_then(|app| launches.iter().find(|l| l.app == app).copied())
        } else {
            None
        };
        if !windows && launch.is_none() {
            return None;
        }
        let (process, rss) = self.identity(pid)?;
        Some(Candidate {
            process,
            rss,
            windows,
            launch,
        })
    }

    /// The cached game is kept only while it and the Steam launch it relied on still run.
    fn still_valid(&mut self, known: Candidate, blacklist: &[&str]) -> bool {
        let pid = known.process.pid;
        // A successful exec keeps the PID and start time but may change credentials and environment.
        self.owned(pid)
            && self.read(pid, "cmdline", CMDLINE_LIMIT)
            && self.screen(blacklist) == Some(known.windows)
            && self
                .identity(pid)
                .is_some_and(|(id, _)| id == known.process)
            && known.launch.is_none_or(|launch| {
                self.read(pid, "environ", ENVIRON_LIMIT)
                    && environ_app(&self.buf) == Some(launch.app)
                    && self.launch_alive(launch)
            })
    }

    fn scan(&mut self, blacklist: &[&str]) -> Option<Candidate> {
        let mut launches = Vec::new();
        let mut screened = Vec::new();
        for entry in fs::read_dir(self.root()).ok()?.flatten() {
            let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) else {
                continue;
            };
            if pid <= 1 || !self.read(pid, "cmdline", CMDLINE_LIMIT) {
                continue;
            }
            if let Some(app) = launch_app(&self.buf) {
                if self.owned(pid)
                    && let Some((reaper, _)) = self.identity(pid)
                {
                    launches.push(Launch { reaper, app });
                }
            } else if let Some(windows) = self.screen(blacklist) {
                screened.push((pid, windows));
            }
        }
        // Native processes need a live launch, which also bounds environ reads to Steam sessions.
        screened
            .into_iter()
            .filter(|&(_, windows)| windows || !launches.is_empty())
            .filter_map(|(pid, windows)| self.evaluate(pid, windows, &launches))
            .max_by_key(Candidate::rank)
    }

    /// Whether `game` is still the same process instance (one `/proc` read).
    pub fn still(&mut self, game: &Game) -> bool {
        self.identity(game.process.pid)
            .is_some_and(|(process, _)| process == game.process)
    }

    /// Who `pid` is: executable, Steam app and start time. A few small `/proc` reads, so callers
    /// ask when the process changes rather than on every tick.
    pub fn identify(&mut self, pid: u32) -> Option<Game> {
        let (process, _) = self.identity(pid)?;
        if !self.read(pid, "cmdline", CMDLINE_LIMIT) {
            return None;
        }
        let exe = String::from_utf8_lossy(basename(argv0(&self.buf))).into_owned();
        if exe.is_empty() {
            return None;
        }
        let known = self
            .detected
            .filter(|c| c.process == process)
            .and_then(|c| c.launch.map(|l| l.app));
        let app = known.or_else(|| {
            self.read(pid, "environ", ENVIRON_LIMIT)
                .then(|| environ_app(&self.buf))
                .flatten()
        });
        Some(Game {
            process,
            exe,
            steam_app_id: app.and_then(|id| u32::try_from(id).ok()).unwrap_or(0),
        })
    }

    pub fn find(&mut self, target: &str) -> Option<u32> {
        let target_bytes = target.as_bytes();
        if let Some(pid) = self.pid
            && self.matches_pid(pid, target_bytes)
        {
            return Some(pid);
        }
        let mut found = None;
        for entry in fs::read_dir(self.root()).ok()?.flatten() {
            let name = entry.file_name();
            let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
                continue;
            };
            if self.matches_pid(pid, target_bytes) {
                found = Some(pid);
                break;
            }
        }
        self.pid = found;
        found
    }

    /// Find a running game owned by this user, excluding blacklisted executable names.
    ///
    /// A process qualifies with a Windows-form argv0 set by Wine (`X:\...\name.exe`), or with a
    /// nonzero Steam app ID matching a live same-user `reaper SteamLaunch AppId=N`. Ordinary
    /// desktop and system processes never qualify. The result stays fixed while it is valid.
    pub fn find_any(&mut self, blacklist: &[&str]) -> Option<u32> {
        if let Some(known) = self.detected
            && self.still_valid(known, blacklist)
        {
            return Some(known.process.pid);
        }
        self.detected = self.scan(blacklist);
        self.detected.map(|c| c.process.pid)
    }
}

#[cfg(test)]
mod probe_tests {
    use super::GameProbe;
    use std::{fs, path::PathBuf};

    /// A synthetic `/proc` tree; nothing touches real processes.
    struct Proc(PathBuf);

    impl Proc {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("vitals-monitor-proc-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }

        fn add(&self, pid: u32, argv: &[&str], env: &[&str], start: u64, rss: u64) -> &Self {
            let dir = self.0.join(pid.to_string());
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir(&dir).unwrap();
            let join = |parts: &[&str]| {
                parts
                    .iter()
                    .flat_map(|p| p.bytes().chain([0]))
                    .collect::<Vec<_>>()
            };
            fs::write(dir.join("cmdline"), join(argv)).unwrap();
            fs::write(dir.join("environ"), join(env)).unwrap();
            let mut fields = vec!["0".to_string(); 22];
            fields[0] = "S".into();
            fields[19] = start.to_string();
            fields[21] = rss.to_string();
            // The comm contains ") " to exercise last-parenthesis parsing.
            let stat = format!("{pid} (odd) name) {}\n", fields.join(" "));
            fs::write(dir.join("stat"), stat).unwrap();
            self
        }

        fn remove(&self, pid: u32) {
            fs::remove_dir_all(self.0.join(pid.to_string())).unwrap();
        }

        fn probe(&self) -> GameProbe {
            GameProbe {
                root: self.0.to_string_lossy().into_owned(),
                ..GameProbe::default()
            }
        }
    }

    impl Drop for Proc {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const APP: &[&str] = &["SteamAppId=1234"];
    const LAUNCH: &[&str] = &["reaper", "SteamLaunch", "AppId=1234", "--", "x"];

    fn desktop(name: &str) -> Proc {
        let proc = Proc::new(name);
        proc.add(1, &["/sbin/init"], &[], 1, 3000)
            .add(2, &[], &[], 1, 0)
            .add(310, &["/usr/lib/systemd/systemd-journald"], &[], 2, 9000)
            .add(320, &["/usr/bin/niri", "--session"], &[], 3, 90000)
            .add(330, &["kitty"], &[], 4, 50000)
            .add(340, &["/usr/lib/firefox/firefox"], &[], 5, 900000);
        proc
    }

    #[test]
    fn desktop_runtime_helpers_and_false_exe_names_are_not_games() {
        let proc = desktop("desktop");
        proc.add(400, &["wineserver"], &[], 7, 100)
            .add(401, &["C:\\windows\\system32\\services.exe"], &[], 7, 100)
            .add(
                402,
                &["C:\\windows\\system32\\explorer.exe", "/desktop"],
                &[],
                7,
                100,
            )
            .add(403, &["/usr/bin/tool.exe"], &[], 7, 9_000_000)
            .add(404, &["notes.exe"], &[], 7, 9_000_000)
            .add(405, &["./build/App.EXE"], &[], 7, 9_000_000)
            .add(406, &["C:game.exe"], &[], 7, 9_000_000);
        assert_eq!(proc.probe().find_any(&[]), None);
        // PID 1 never qualifies, whatever it looks like.
        proc.add(1, &["Z:\\init\\Game.exe"], &[], 1, 9_000_000);
        assert_eq!(proc.probe().find_any(&[]), None);
    }

    #[test]
    fn detects_windows_form_game_and_honours_blacklist() {
        let proc = desktop("wine");
        proc.add(
            500,
            &["Z:\\home\\u\\WW\\Client-Win64-Shipping.exe"],
            &[],
            8,
            4_000_000,
        );
        assert_eq!(proc.probe().find_any(&[]), Some(500));
        assert_eq!(proc.probe().find_any(&["client-win64-shipping.EXE"]), None);
    }

    #[test]
    fn native_game_needs_a_matching_steam_launch() {
        let proc = desktop("native");
        proc.add(600, &["/games/Game/game.x86_64"], APP, 9, 500_000)
            .add(601, &["/usr/bin/python3", "proton"], APP, 9, 9_000_000)
            .add(602, &["pressure-vessel-wrap"], APP, 9, 9_000_000)
            .add(603, &["/games/zero"], &["SteamAppId=0"], 9, 9_000_000);
        assert_eq!(proc.probe().find_any(&[]), None);
        proc.add(
            599,
            &["reaper", "SteamLaunch", "AppId=999", "--", "x"],
            APP,
            9,
            1,
        );
        assert_eq!(proc.probe().find_any(&[]), None, "mismatched app ID");
        proc.add(599, &["reaper", "AppId=1234", "--", "x"], APP, 9, 1);
        assert_eq!(proc.probe().find_any(&[]), None, "not a SteamLaunch");
        proc.add(599, LAUNCH, APP, 9, 1);
        assert_eq!(proc.probe().find_any(&[]), Some(600));
    }

    #[test]
    fn steam_evidence_expires_with_its_launch() {
        let proc = desktop("expire");
        proc.add(599, LAUNCH, APP, 9, 1)
            .add(600, &["/games/game.x86_64"], APP, 10, 500)
            .add(700, &["Z:\\g\\Plain.exe"], &[], 10, 9_000_000);
        let mut probe = proc.probe();
        assert_eq!(probe.find_any(&[]), Some(600), "launch outranks size");
        // A different launch reusing the reaper's PID does not keep the native match alive.
        proc.add(599, &["reaper", "SteamLaunch", "AppId=77"], APP, 50, 1);
        assert_eq!(probe.find_any(&[]), Some(700));
        proc.remove(599);
        proc.remove(700);
        assert_eq!(probe.find_any(&[]), None, "stale native match");
    }

    #[test]
    fn cached_steam_match_rechecks_environment_after_exec() {
        let proc = desktop("exec");
        proc.add(599, LAUNCH, APP, 9, 1)
            .add(600, &["/games/game.x86_64"], APP, 10, 500);
        let mut probe = proc.probe();
        assert_eq!(probe.find_any(&[]), Some(600));
        // Same PID and start time, but the new image carries a different app ID.
        proc.add(600, &["/games/game.x86_64"], &["SteamAppId=77"], 10, 500);
        assert_eq!(probe.find_any(&[]), None);
    }

    #[test]
    fn proton_game_falls_back_to_wine_evidence_when_launch_ends() {
        let proc = desktop("proton");
        proc.add(599, LAUNCH, APP, 9, 1)
            .add(800, &["Z:\\g\\Proton.exe"], APP, 10, 10);
        let mut probe = proc.probe();
        assert_eq!(probe.find_any(&[]), Some(800));
        proc.remove(599);
        assert_eq!(probe.find_any(&[]), Some(800));
        proc.remove(800);
        assert_eq!(probe.find_any(&[]), None);
    }

    #[test]
    fn ranking_and_cache_are_stable() {
        let proc = desktop("rank");
        proc.add(900, &["Z:\\a\\Small.exe"], &[], 10, 1000)
            .add(902, &["Z:\\c\\Twin.exe"], &[], 10, 5000)
            .add(901, &["Z:\\b\\Big.exe"], &[], 10, 5000);
        let mut probe = proc.probe();
        assert_eq!(probe.find_any(&[]), Some(901), "larger rss, then lower PID");
        proc.add(903, &["Z:\\d\\Huge.exe"], &[], 11, 9_000_000);
        assert_eq!(
            probe.find_any(&[]),
            Some(901),
            "running game is not displaced"
        );
        proc.add(901, &["Z:\\b\\Big.exe"], &[], 99, 5000);
        assert_eq!(
            probe.find_any(&[]),
            Some(903),
            "reused PID triggers a rescan"
        );
    }

    #[test]
    fn identifies_exe_steam_app_and_process_instance() {
        let proc = desktop("identify");
        proc.add(599, LAUNCH, APP, 9, 1)
            .add(600, &["/games/game.x86_64"], APP, 10, 500)
            .add(700, &["Z:\\g\\Plain.exe"], &[], 11, 100)
            .add(
                701,
                &["Z:\\g\\Proton.exe"],
                &["A=b", "STEAM_COMPAT_APP_ID=77"],
                12,
                100,
            )
            .add(
                702,
                &["Z:\\g\\Huge.exe"],
                &["SteamAppId=99999999999"],
                13,
                100,
            );
        let mut probe = proc.probe();
        assert_eq!(probe.find_any(&[]), Some(600));
        let native = probe.identify(600).unwrap();
        assert_eq!(
            (native.exe.as_str(), native.steam_app_id),
            ("game.x86_64", 1234)
        );
        let plain = probe.identify(700).unwrap();
        assert_eq!((plain.exe.as_str(), plain.steam_app_id), ("Plain.exe", 0));
        assert_eq!(probe.identify(701).unwrap().steam_app_id, 77);
        assert_eq!(
            probe.identify(702).unwrap().steam_app_id,
            0,
            "does not fit u32"
        );
        assert!(probe.identify(9999).is_none());
        // The same PID started again is a different process.
        proc.add(700, &["Z:\\g\\Plain.exe"], &[], 50, 100);
        let again = probe.identify(700).unwrap();
        assert_eq!(again.pid(), plain.pid());
        assert_ne!(again.key(), plain.key());
    }

    #[test]
    fn named_target_matching_is_unchanged() {
        let proc = desktop("named");
        proc.add(
            1000,
            &["Z:\\x\\Client-Win64-Shipping.exe", "-dx12"],
            &[],
            40,
            1,
        );
        let mut probe = proc.probe();
        assert_eq!(probe.find("client-win64-shipping.exe"), Some(1000));
        assert_eq!(probe.find("kitty"), Some(330));
        assert_eq!(probe.find("Shipping.exe"), None);
        proc.remove(1000);
        assert_eq!(probe.find("Client-Win64-Shipping.exe"), None);
    }
}

#[cfg(test)]
mod tests {
    use super::FrameTail;
    use std::{
        fs::{self, OpenOptions},
        io::Write,
    };

    #[test]
    fn raw_frame_times_are_only_new_rows_and_only_when_collecting() {
        let dir = std::env::temp_dir().join(format!("vitals-monitor-raw-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap();
        let path = dir.join("timing");
        let mut tail = FrameTail::default();

        // Not collecting: nothing is kept.
        fs::write(&path, "1 16 16 - - 0\n2 32 16 - - 0\n").unwrap();
        tail.sample(&path).unwrap();
        assert!(tail.new_frame_times().is_empty());

        // Collection starts after the history was read.
        tail.collect_raw(true);
        tail.sample(&path).unwrap();
        assert!(tail.new_frame_times().is_empty(), "history is excluded");
        let mut writer = OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(writer, "3 50 18 - - 0\n4 70 20 - - 0").unwrap();
        tail.sample(&path).unwrap();
        assert_eq!(tail.new_frame_times(), [18., 20.]);
        tail.sample(&path).unwrap();
        assert!(
            tail.new_frame_times().is_empty(),
            "nothing is reported twice"
        );

        tail.collect_raw(false);
        writeln!(writer, "5 90 20 - - 0").unwrap();
        tail.sample(&path).unwrap();
        assert!(tail.new_frame_times().is_empty());

        // A tail that never opened the file: an existing file is history on first sight...
        let mut late = FrameTail::default();
        late.collect_raw(true);
        late.sample(&path).unwrap();
        assert!(late.new_frame_times().is_empty());
        // ...but a file that appears after collection began is entirely new.
        let created = dir.join("created");
        let mut early = FrameTail::default();
        early.collect_raw(true);
        assert!(early.sample(&created).is_none());
        // File timestamps come from a coarse clock.
        std::thread::sleep(std::time::Duration::from_millis(50));
        fs::write(&created, "1 10 10 - - 0\n2 25 15 - - 0\n").unwrap();
        early.sample(&created).unwrap();
        assert_eq!(early.new_frame_times(), [10., 15.]);
        // A replaced file is followed from the start and is new too.
        let replacement = dir.join("replacement");
        fs::write(&replacement, "1 8 8 - - 0\n").unwrap();
        fs::rename(replacement, &created).unwrap();
        early.sample(&created).unwrap();
        assert_eq!(early.new_frame_times(), [8.]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn live_tail_ignores_partial_lines_and_drops_old_session() {
        let dir = std::env::temp_dir().join(format!("vitals-monitor-tail-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap();
        let path = dir.join("timing");
        fs::write(&path, "1 16 16 - - 3\n2 32 16 - - 3").unwrap();
        let mut tail = FrameTail::default();
        let first = tail.sample(&path).unwrap();
        assert_eq!(first.render, 62.5);
        assert_eq!(first.generated, Some(250.));
        let mut writer = OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(writer).unwrap();
        let next = tail.sample(&path).unwrap();
        assert_eq!(next.batch_peak_ms, Some(16.));
        writeln!(writer, "# ==== session b\n1 10 10 - - -").unwrap();
        let after = tail.sample(&path).unwrap();
        assert_eq!(after.render, 100.);
        assert_eq!(after.generated, None);
        let replacement = dir.join("replacement");
        fs::write(&replacement, "1 8 8 - - 1\n").unwrap();
        fs::rename(replacement, &path).unwrap();
        assert_eq!(tail.sample(&path).unwrap().generated, Some(250.));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn tail_reports_why_it_has_no_frames() {
        use super::Fault;
        let dir = std::env::temp_dir().join(format!("vitals-monitor-fault-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap();
        let path = dir.join("timing");
        let mut tail = FrameTail::default();

        assert!(tail.sample(&path).is_none());
        assert_eq!(tail.health().fault, Fault::Missing);
        assert!(!tail.health().ok && tail.health().last_ok.is_none());

        // A directory where the file should be: present, but not something to read frames from.
        fs::create_dir(&path).unwrap();
        assert!(tail.sample(&path).is_none());
        assert_eq!(tail.health().fault, Fault::Unreadable);
        fs::remove_dir(&path).unwrap();

        fs::write(&path, "nothing parseable here\n").unwrap();
        assert!(tail.sample(&path).is_none());
        assert_eq!(tail.health().fault, Fault::NoData);

        // A new file, as a game restarting its log would create.
        let fresh = dir.join("fresh");
        fs::write(&fresh, "1 16 16 - - 3\n2 32 16 - - 3\n").unwrap();
        fs::rename(&fresh, &path).unwrap();
        assert!(tail.sample(&path).is_some());
        assert!(tail.health().ok && tail.health().last_ok.is_some());

        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(30);
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(tail.sample(&path).is_none());
        assert!(matches!(tail.health().fault, Fault::Stale(d) if d.as_secs() >= 29));
        assert!(!tail.health().ok, "the last success is kept only as a time");
        assert!(tail.health().last_ok.is_some());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn falls_back_to_second_summaries_after_frame_row_cap() {
        let dir =
            std::env::temp_dir().join(format!("vitals-monitor-second-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir).unwrap();
        let path = dir.join("timing");
        fs::write(
            &path,
            "# context from frame 0: sr 1506x847 -> 2560x1440 preset ? kernels game\n1 16 16 - - -\n# cap: frame rows stop at frame 2\n# second 1  frames 60  fps 60.00  dt 16.667 16.600 18.000 22.500  sr 0.900 0.900 1.000 1.100  fg 7.000 7.000 7.500 8.000  n 3  gdt 16.667 16.600 18.000 22.500  gpu 98%  fb 55%\n",
        )
        .unwrap();

        let mut tail = FrameTail::default();
        let capped = tail.sample(&path).unwrap();
        assert_eq!(capped.render, 60.0);
        assert_eq!(capped.generated, Some(240.0));
        assert_eq!(capped.average_ms, 16.667);
        assert_eq!(capped.peak_ms, 22.5);
        assert_eq!(capped.batch_peak_ms, Some(22.5));
        assert_eq!(capped.p50_ms, Some(16.6));
        assert_eq!(capped.p95_ms, Some(18.0));
        assert_eq!(capped.sr_ms, Some(0.9));
        assert_eq!(capped.fg_ms, Some(7.0));
        assert_eq!(capped.fg_factor, Some(4));
        assert_eq!(capped.sr_res, Some((1506, 847)));
        assert_eq!(capped.out_res, Some((2560, 1440)));

        let idle = tail.sample(&path).unwrap();
        assert_eq!(idle.render, 60.0);
        assert_eq!(idle.batch_peak_ms, None);

        let mut writer = OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(
            writer,
            "# second 2  frames 50  fps 50.00  dt 20.000 19.800 21.000 24.000  sr 0.800 0.800 0.900 1.000  gdt 20.000 19.800 21.000 24.000  gpu 90%  fb 50%"
        )
        .unwrap();
        let next = tail.sample(&path).unwrap();
        assert_eq!(next.render, 50.0);
        assert_eq!(next.generated, None);
        assert_eq!(next.average_ms, 20.0);
        assert_eq!(next.peak_ms, 24.0);
        assert_eq!(next.batch_peak_ms, Some(24.0));
        assert_eq!(next.fg_ms, None);
        assert_eq!(next.fg_factor, None);

        fs::remove_dir_all(dir).unwrap();
    }
}
