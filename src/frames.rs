use std::{
    collections::VecDeque,
    fmt::Write as _,
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

const TAIL: u64 = 16 * 1024;
const MAX_READ: u64 = 128 * 1024;
// A game may truncate and refill its file between polls without changing the inode.
const OVERLAP: usize = 128;
/// Rates and averages follow the last second of frames.
const RATE_MS: f64 = 1000.;
/// Percentiles and the peak need more: P99 of fewer than 100 frames is just the slowest one.
const STATS_MS: f64 = 10_000.;
const MAX_STATS: usize = 16_384;

#[derive(Default, Clone, Copy, Debug)]
pub struct Frames {
    pub render: f64,
    pub generated: Option<f64>,
    pub average_ms: f64,
    pub peak_ms: Option<f64>,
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
    peak_ms: Option<f64>,
    sr_ms: Option<f64>,
    fg_ms: Option<f64>,
    fg_factor: Option<u8>,
}

#[derive(Default)]
pub struct FrameTail {
    file: Option<File>,
    id: (u64, u64),
    cursor: TailCursor,
    samples: VecDeque<FrameSample>,
    /// Log time and frame time (ms) of the last `STATS_MS`.
    window: VecDeque<(f64, f64)>,
    saw_frame_row: bool,
    summary: Option<SecondSummary>,
    sr_res: Option<(u32, u32)>,
    out_res: Option<(u32, u32)>,
    bytes: Vec<u8>,
    scratch: Vec<f64>,
    cached: Option<Frames>,
    health: TailHealth,
    /// Whether rows read from now on are also kept as raw values for a recording.
    collect: bool,
    /// When collection began, while no file had been opened yet. A file created after that is new
    /// in its entirety; one that was already there is history.
    collect_since: Option<SystemTime>,
    /// Raw frame times (ms) first read by the latest `sample`; empty unless `collect` is on.
    fresh: Vec<f64>,
}

#[derive(Default)]
struct TailCursor {
    /// A previously empty file may receive a full batch; an unopened file has no cursor yet.
    offset: Option<u64>,
    /// Bytes immediately preceding the cursor, checked even on equal-size rewrites.
    marker: Vec<u8>,
    /// An unfinished row is reread from disk when there is more input.
    partial: usize,
    discard: bool,
}

enum Batch {
    Unchanged,
    Appended(usize),
    Restarted(usize),
}

impl TailCursor {
    fn advance(&mut self, len: u64, bytes: &[u8]) {
        self.offset = Some(len);
        self.marker.clear();
        self.marker
            .extend_from_slice(&bytes[bytes.len().saturating_sub(OVERLAP)..]);
        self.partial = 0;
    }

    /// Skip stale history, including a partial line that might finish after collection starts.
    fn skip(&mut self, file: &File, len: u64, bytes: &mut Vec<u8>) -> io::Result<()> {
        let start = len.saturating_sub(OVERLAP as u64);
        bytes.resize((len - start) as usize, 0);
        file.read_exact_at(bytes, start)?;
        self.advance(len, bytes);
        self.discard = bytes.last().is_some_and(|&b| b != b'\n');
        Ok(())
    }

    /// Read the overlap and new data together, bounded by the size we observed. A concurrent
    /// truncation can cause a short read; positional IO leaves the cursor intact on failure.
    fn load(&mut self, file: &File, len: u64, bytes: &mut Vec<u8>) -> io::Result<Batch> {
        if let Some(offset) = self.offset
            && let Some(added) = len.checked_sub(offset)
            && added <= MAX_READ
        {
            let overlap = if added == 0 {
                self.marker.len()
            } else {
                self.marker.len().max(self.partial)
            };
            bytes.resize(overlap + added as usize, 0);
            file.read_exact_at(bytes, offset - overlap as u64)?;
            if bytes[..overlap].ends_with(&self.marker) {
                if added == 0 {
                    return Ok(Batch::Unchanged);
                }
                let first = overlap - self.partial;
                self.advance(len, bytes);
                return Ok(Batch::Appended(first));
            }
        }
        // Seek to the last TAIL bytes. The preceding byte tells us whether the first line
        // starts exactly at the cut, so we don't discard a complete frame at that boundary.
        let start = len.saturating_sub(TAIL + 1);
        bytes.resize((len - start) as usize, 0);
        file.read_exact_at(bytes, start)?;
        self.advance(len, bytes);
        self.discard = len > TAIL && bytes[0] != b'\n';
        Ok(Batch::Restarted(usize::from(len > TAIL)))
    }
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
    let generated = generated_factor.map(|n| render * (1. + f64::from(n)));
    Some(SecondSummary {
        render,
        generated,
        average_ms,
        p50_ms: dt_p50,
        p95_ms: dt_p95,
        peak_ms: dt_max,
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
        if on
            && !self.collect
            && let Some(file) = self.file.as_ref()
        {
            // A write may have landed since the warm-up read. Mark the actual EOF now, and
            // exclude any incomplete row whose first byte predates the recording.
            if file
                .metadata()
                .and_then(|m| self.cursor.skip(file, m.len(), &mut self.bytes))
                .is_err()
            {
                // Treat the next sight of this file as history if no boundary could be read.
                self.file = None;
            }
            // Recorded FPS and fallback statistics must not inherit the warm-up window (which
            // may contain preview data). Keep resolution metadata because it is logged only once.
            self.clear_measurements();
            self.health = TailHealth::default();
        }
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
        frames
    }

    fn fail<T>(&mut self, fault: Fault) -> Option<T> {
        self.health.fault = fault;
        None
    }

    fn clear_measurements(&mut self) {
        self.samples.clear();
        self.window.clear();
        self.saw_frame_row = false;
        self.summary = None;
        self.cached = None;
    }

    fn clear_window(&mut self) {
        self.clear_measurements();
        self.sr_res = None;
        self.out_res = None;
    }

    fn read(&mut self, path: &Path) -> Option<Frames> {
        let mut meta = match fs::metadata(path) {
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
        if self.file.is_none() || self.id != id {
            // The path can be replaced after the initial check. Opening it non-blocking keeps
            // a FIFO from stalling the HUD before we can inspect the opened descriptor.
            let Ok(file) = File::options()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(path)
            else {
                return self.fail(Fault::Unreadable);
            };
            meta = match file.metadata() {
                Ok(m) if m.is_file() => m,
                _ => return self.fail(Fault::Unreadable),
            };
            // A file followed before is read from where it was left, so what comes now is new. The
            // first look at an existing file is history, unless it was created after collection
            // began (a filesystem without creation times counts it as history).
            keep &= self.file.is_some()
                || self
                    .collect_since
                    .zip(meta.created().ok())
                    .is_some_and(|(since, created)| created >= since);
            self.collect_since = None;
            self.cursor = TailCursor::default();
            self.id = (meta.dev(), meta.ino());
            self.file = Some(file);
        }
        let Ok(modified) = meta.modified() else {
            return self.fail(Fault::Unreadable);
        };
        let idle = SystemTime::now()
            .duration_since(modified)
            .unwrap_or_default();
        let Some(file) = self.file.as_ref() else {
            return self.fail(Fault::Unreadable);
        };
        if idle > Duration::from_secs(3) {
            if self.cursor.skip(file, meta.len(), &mut self.bytes).is_err() {
                return self.fail(Fault::Unreadable);
            }
            self.clear_window();
            return self.fail(Fault::Stale(idle));
        }
        let first = match self.cursor.load(file, meta.len(), &mut self.bytes) {
            Ok(Batch::Unchanged) => return self.cached,
            Ok(Batch::Appended(first)) => first,
            Ok(Batch::Restarted(first)) => {
                self.clear_window();
                first
            }
            Err(_) => return self.fail(Fault::Unreadable),
        };
        let frames = self.parse_rows(first, keep);
        self.cached = frames.map(|f| Frames {
            batch_peak_ms: None,
            ..f
        });
        frames
    }

    fn parse_rows(&mut self, first: usize, keep: bool) -> Option<Frames> {
        let mut batch_peak: Option<f64> = None;
        let mut new_summary = false;
        for line in self.bytes[first..].split_inclusive(|b| *b == b'\n') {
            if !line.ends_with(b"\n") {
                if line.len() > TAIL as usize || (self.collect && !keep) {
                    self.cursor.discard = true;
                } else if !self.cursor.discard {
                    self.cursor.partial = line.len();
                }
                break;
            }
            if std::mem::take(&mut self.cursor.discard) {
                continue;
            }
            let Ok(line) = std::str::from_utf8(line) else {
                continue;
            };
            if line.contains("==== session") {
                self.samples.clear();
                self.window.clear();
                self.saw_frame_row = false;
                self.summary = None;
                self.sr_res = None;
                self.out_res = None;
                batch_peak = None;
                new_summary = false;
                continue;
            }
            if line.starts_with("# cap:") {
                self.samples.clear();
                self.window.clear();
                self.saw_frame_row = false;
                self.summary = None;
                batch_peak = None;
                new_summary = false;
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
            if self.collect && !keep {
                // A previously inaccessible log first seen mid-recording may predate it.
                // Its context is useful but neither the rows nor summaries are current.
                continue;
            }
            if let Some(summary) = parse_second(line) {
                if !self.saw_frame_row {
                    self.samples.clear();
                    self.window.clear();
                    batch_peak = None;
                }
                self.saw_frame_row = false;
                self.summary = Some(summary);
                new_summary = true;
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
                self.window.clear();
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
            while self.samples.len() > 4096
                || self.samples.front().is_some_and(|s| s.t < t - RATE_MS)
            {
                self.samples.pop_front();
            }
            self.window.push_back((t, dt));
            while self.window.len() > MAX_STATS
                || self.window.front().is_some_and(|w| w.0 < t - STATS_MS)
            {
                self.window.pop_front();
            }
            batch_peak = Some(batch_peak.map_or(dt, |p| p.max(dt)));
        }
        if batch_peak.is_some() || new_summary {
            self.health.last_ok = Some(Instant::now());
        }
        if self.bytes.capacity() > (TAIL as usize) * 2 {
            self.bytes.clear();
            self.bytes.shrink_to(TAIL as usize);
        }

        if !self.samples.is_empty() {
            // A comment or an incomplete line can advance the file without changing any
            // frame timing. Only a resolution update may need propagating in this case.
            if batch_peak.is_none()
                && let Some(cached) = self.cached
            {
                return Some(Frames {
                    sr_res: self.sr_res,
                    out_res: self.out_res,
                    ..cached
                });
            }
            let mut sum = 0.0_f64;
            let mut gen_sum = 0_u32;
            let mut max_n = 0_u8;
            let mut sr_sum = 0.0_f64;
            let mut sr_cnt = 0_u32;
            let mut fg_sum = 0.0_f64;
            let mut fg_cnt = 0_u32;
            for s in &self.samples {
                sum += s.dt;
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
            }
            if sum > 0. {
                let count = self.samples.len() as f64;
                self.scratch.clear();
                self.scratch.extend(self.window.iter().map(|w| w.1));
                self.scratch.sort_unstable_by(f64::total_cmp);
                let len = self.scratch.len();
                // Nearest rank, just like the recording histogram. Ranks start at one.
                let percentile = |p: usize| self.scratch[(len * p).div_ceil(100) - 1];
                let p50_ms = Some(percentile(50));
                let p95_ms = Some(percentile(95));
                let p99_ms = percentile(99);
                return Some(Frames {
                    render: 1000. * count / sum,
                    generated: (gen_sum > 0).then(|| 1000. * (count + f64::from(gen_sum)) / sum),
                    average_ms: sum / count,
                    peak_ms: self.scratch.last().copied(),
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
            batch_peak_ms: summary.peak_ms.filter(|_| new_summary),
            p50_ms: summary.p50_ms,
            p95_ms: summary.p95_ms,
            // The per-second log reports a maximum, not a P99.
            low_1pct_fps: None,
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
/// A modded Minecraft class path alone can take tens of kilobytes, ahead of the main class.
const JAVA_CMDLINE_LIMIT: u64 = 256 * 1024;
const ENVIRON_LIMIT: u64 = 64 * 1024;

/// What a Minecraft client is called instead of `java`.
const MINECRAFT: &str = "Minecraft";
/// Main classes only a Minecraft client has. Servers use others.
const MINECRAFT_MAINS: &[&str] = &[
    "net.fabricmc.loader.impl.launch.knot.KnotClient",
    "net.minecraft.client.main.Main",
    "net.minecraft.launchwrapper.Launch",
    "org.multimc.EntryPoint",
    "org.prismlauncher.EntryPoint",
    "org.quiltmc.loader.impl.launch.knot.KnotClient",
];
/// Native games and emulators that are often started without Steam. Only names that no ordinary
/// program shares belong here.
const NATIVE_GAMES: &[&str] = &[
    "azahar",
    "cemu",
    "dolphin-emu",
    "duckstation-qt",
    "factorio",
    "luanti",
    "mcpelauncher-client",
    "minetest",
    "openrct2",
    "openttd",
    "osu!",
    "pcsx2-qt",
    "ppssppqt",
    "ppssppsdl",
    "pyrogenesis",
    "retroarch",
    "rpcs3",
    "ryujinx",
    "supertux2",
    "supertuxkart",
    "veloren-voxygen",
    "xemu",
    "xonotic-glx",
    "xonotic-sdl",
];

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

/// What a command line says about its process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    /// A Windows program run by Wine.
    Windows,
    /// A native program recognised as a game by itself.
    Game,
    /// Any other native program; a game only with a Steam launch.
    Other,
}

#[derive(Clone, Copy, Debug)]
struct Candidate {
    process: Identity,
    rss: u64,
    kind: Kind,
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

    /// Clearly a better choice than `current`: Steam evidence it lacks, or over twice its size.
    /// The margin keeps similar processes from trading places.
    fn outranks(&self, current: &Self) -> bool {
        match (self.launch.is_some(), current.launch.is_some()) {
            (true, false) => true,
            (false, true) => false,
            _ => self.rss / 2 > current.rss,
        }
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
    /// When a valid choice is next compared with everything else that runs.
    review_at: Option<Instant>,
    /// A better candidate seen by the last review; it must win the next one too.
    challenger: Option<Identity>,
}

/// How often a tracked game is compared with newer processes, e.g. the game its launcher started.
const REVIEW: Duration = Duration::from_secs(12);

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

/// A Java process running a Minecraft client, whichever launcher started it.
fn is_minecraft(cmdline: &[u8]) -> bool {
    basename(argv0(cmdline)) == b"java"
        && cmdline.split(|b| *b == 0).skip(1).any(|arg| {
            // Forge shares its main class with the server, but only clients get an asset index.
            arg == b"--assetIndex" || MINECRAFT_MAINS.iter().any(|main| arg == main.as_bytes())
        })
}

/// A native build made by a common engine: Unreal's executable suffix, or the data that Unity and
/// Godot keep next to the executable.
fn is_engine_build(name: &str, exe: impl FnOnce() -> Option<PathBuf>) -> bool {
    if name.ends_with("-Linux-Shipping") {
        return true;
    }
    let Some(stem) = name
        .strip_suffix(".x86_64")
        .or_else(|| name.strip_suffix(".x86"))
    else {
        return false;
    };
    exe().is_some_and(|exe| {
        exe.with_file_name(format!("{stem}_Data")).is_dir()
            || exe.with_file_name(format!("{stem}.pck")).is_file()
    })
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
    /// Lend scratch storage to a worker, keeping the sticky PID choice available
    /// for a synchronous recording request while that worker is running.
    pub fn for_background_scan(&mut self) -> Self {
        Self {
            pid: self.pid,
            detected: self.detected,
            review_at: self.review_at,
            challenger: self.challenger,
            root: self.root.clone(),
            path: std::mem::take(&mut self.path),
            buf: std::mem::take(&mut self.buf),
        }
    }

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

    fn read_cmdline(&mut self, pid: u32) -> bool {
        self.read(pid, "cmdline", CMDLINE_LIMIT)
            && (self.buf.len() as u64 != CMDLINE_LIMIT
                || basename(argv0(&self.buf)) != b"java"
                || self.read(pid, "cmdline", JAVA_CMDLINE_LIMIT))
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

    /// Classifies the command line of `pid` in `buf`, unless blacklisted or a runtime helper.
    fn screen(&self, pid: u32, blacklist: &[&str]) -> Option<Kind> {
        let path = argv0(&self.buf);
        let name = std::str::from_utf8(basename(path)).ok()?;
        let windows = is_windows_exe(path);
        let runtime = if windows { WINE_RUNTIME } else { STEAM_RUNTIME };
        let listed = |list: &[&str], name: &str| list.iter().any(|b| name.eq_ignore_ascii_case(b));
        if name.is_empty() || listed(blacklist, name) || listed(runtime, name) {
            return None;
        }
        if windows {
            return Some(Kind::Windows);
        }
        if is_minecraft(&self.buf) {
            return (!listed(blacklist, MINECRAFT)).then_some(Kind::Game);
        }
        let exe = || fs::read_link(format!("{}/{pid}/exe", self.root())).ok();
        Some(
            if listed(NATIVE_GAMES, name) || is_engine_build(name, exe) {
                Kind::Game
            } else {
                Kind::Other
            },
        )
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

    fn evaluate(&mut self, pid: u32, kind: Kind, launches: &[Launch]) -> Option<Candidate> {
        if !self.owned(pid) {
            return None;
        }
        let launch = if !launches.is_empty() && self.read(pid, "environ", ENVIRON_LIMIT) {
            environ_app(&self.buf).and_then(|app| launches.iter().find(|l| l.app == app).copied())
        } else {
            None
        };
        if kind == Kind::Other && launch.is_none() {
            return None;
        }
        let (process, rss) = self.identity(pid)?;
        Some(Candidate {
            process,
            rss,
            kind,
            launch,
        })
    }

    /// The cached game is kept only while it and the Steam launch it relied on still run.
    fn still_valid(&mut self, known: Candidate, blacklist: &[&str]) -> bool {
        let pid = known.process.pid;
        // A successful exec keeps the PID and start time but may change credentials and environment.
        self.owned(pid)
            && self.read_cmdline(pid)
            && self.screen(pid, blacklist) == Some(known.kind)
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
            if pid <= 1 || !self.read_cmdline(pid) {
                continue;
            }
            if let Some(app) = launch_app(&self.buf) {
                if self.owned(pid)
                    && let Some((reaper, _)) = self.identity(pid)
                {
                    launches.push(Launch { reaper, app });
                }
            } else if let Some(kind) = self.screen(pid, blacklist) {
                screened.push((pid, kind));
            }
        }
        // Other native processes need a live launch, which also bounds environ reads to Steam sessions.
        screened
            .into_iter()
            .filter(|&(_, kind)| kind != Kind::Other || !launches.is_empty())
            .filter_map(|(pid, kind)| self.evaluate(pid, kind, &launches))
            .max_by_key(Candidate::rank)
    }

    /// Read the current image even for a cached process: exec preserves start time.
    pub fn identify(&mut self, pid: u32) -> Option<Game> {
        let (process, _) = self.identity(pid)?;
        if !self.read_cmdline(pid) {
            return None;
        }
        // Every Java program is called `java`, so profiles and the HUD could not tell them apart.
        let exe = if is_minecraft(&self.buf) {
            MINECRAFT.into()
        } else {
            String::from_utf8_lossy(basename(argv0(&self.buf))).into_owned()
        };
        if exe.is_empty() {
            return None;
        }
        let app = self
            .read(pid, "environ", ENVIRON_LIMIT)
            .then(|| environ_app(&self.buf))
            .flatten();
        if self.identity(pid)?.0 != process {
            return None;
        }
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

    fn review(&mut self, known: Candidate, blacklist: &[&str]) {
        let better = self.scan(blacklist).filter(|best| {
            best.process != known.process
                && self
                    .identity(known.process.pid)
                    .is_some_and(|(_, rss)| best.outranks(&Candidate { rss, ..known }))
        });
        match better {
            Some(best) if self.challenger == Some(best.process) => {
                self.detected = Some(best);
                self.challenger = None;
            }
            other => self.challenger = other.map(|c| c.process),
        }
    }

    /// Find a running game owned by this user, excluding blacklisted executable names.
    ///
    /// A process qualifies with a Windows-form argv0 set by Wine (`X:\...\name.exe`), with a
    /// nonzero Steam app ID matching a live same-user `reaper SteamLaunch AppId=N`, or as a native
    /// game known by itself: a Minecraft client, a listed name or a common engine's build. Ordinary
    /// desktop and system processes never qualify. The result stays fixed while it is valid, unless
    /// two reviews in a row find the same clearly better process (a game started by a launcher
    /// that stays open). `hold` skips reviews, so a recording keeps its game.
    pub fn find_any(&mut self, blacklist: &[&str], hold: bool) -> Option<u32> {
        self.find_any_at(blacklist, hold, Instant::now())
    }

    fn find_any_at(&mut self, blacklist: &[&str], hold: bool, now: Instant) -> Option<u32> {
        if let Some(known) = self.detected
            && self.still_valid(known, blacklist)
        {
            if hold {
                self.challenger = None;
            } else if self.review_at.is_none_or(|at| now >= at) {
                self.review_at = Some(now + REVIEW);
                self.review(known, blacklist);
            }
            return self.detected.map(|c| c.process.pid);
        }
        self.review_at = Some(now + REVIEW);
        self.challenger = None;
        self.detected = self.scan(blacklist);
        self.detected.map(|c| c.process.pid)
    }
}

#[cfg(test)]
mod probe_tests {
    use super::{GameProbe, REVIEW};
    use std::{fs, path::PathBuf, time::Instant};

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
        assert_eq!(proc.probe().find_any(&[], false), None);
        // PID 1 never qualifies, whatever it looks like.
        proc.add(1, &["Z:\\init\\Game.exe"], &[], 1, 9_000_000);
        assert_eq!(proc.probe().find_any(&[], false), None);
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
        assert_eq!(proc.probe().find_any(&[], false), Some(500));
        assert_eq!(
            proc.probe().find_any(&["client-win64-shipping.EXE"], false),
            None
        );
    }

    #[test]
    fn native_game_needs_a_matching_steam_launch() {
        let proc = desktop("native");
        proc.add(600, &["/games/Game/game.x86_64"], APP, 9, 500_000)
            .add(601, &["/usr/bin/python3", "proton"], APP, 9, 9_000_000)
            .add(602, &["pressure-vessel-wrap"], APP, 9, 9_000_000)
            .add(603, &["/games/zero"], &["SteamAppId=0"], 9, 9_000_000);
        assert_eq!(proc.probe().find_any(&[], false), None);
        proc.add(
            599,
            &["reaper", "SteamLaunch", "AppId=999", "--", "x"],
            APP,
            9,
            1,
        );
        assert_eq!(proc.probe().find_any(&[], false), None, "mismatched app ID");
        proc.add(599, &["reaper", "AppId=1234", "--", "x"], APP, 9, 1);
        assert_eq!(proc.probe().find_any(&[], false), None, "not a SteamLaunch");
        proc.add(599, LAUNCH, APP, 9, 1);
        assert_eq!(proc.probe().find_any(&[], false), Some(600));
    }

    #[test]
    fn detects_minecraft_clients_but_no_other_java() {
        let java = "/usr/lib/jvm/java-21/bin/java";
        let long = format!("/libraries/{}", "mod.jar:".repeat(8000));
        let forge = "cpw.mods.bootstraplauncher.BootstrapLauncher";
        let clients: &[&[&str]] = &[
            &[java, "-cp", "NewLaunch.jar", "org.prismlauncher.EntryPoint"],
            &[java, "-cp", &long, "net.minecraft.client.main.Main"],
            &[java, "-cp", &long, forge, "--assetIndex", "5"],
        ];
        for argv in clients {
            let proc = desktop("minecraft");
            proc.add(500, argv, &[], 8, 4000);
            let mut probe = proc.probe();
            assert_eq!(probe.find_any(&[], false), Some(500));
            assert_eq!(probe.find_any(&[], false), Some(500), "stays valid");
            assert_eq!(probe.identify(500).unwrap().exe, "Minecraft");
            for name in ["java", "minecraft"] {
                assert_eq!(proc.probe().find_any(&[name], false), None);
            }
        }
        let proc = desktop("java");
        proc.add(500, &[java, "-jar", "server.jar", "nogui"], &[], 8, 9000)
            .add(501, &[java, "net.minecraft.server.Main"], &[], 8, 9000)
            .add(
                502,
                &[java, forge, "--launchTarget", "forgeserver"],
                &[],
                8,
                9,
            )
            .add(
                503,
                &[java, "-cp", &long, "com.intellij.idea.Main"],
                &[],
                8,
                9,
            )
            .add(504, &["grep", "net.minecraft.client.main.Main"], &[], 8, 9);
        let mut probe = proc.probe();
        assert_eq!(probe.find_any(&[], false), None);
        assert_eq!(probe.identify(503).unwrap().exe, "java");
    }

    #[test]
    fn detects_native_games_without_steam() {
        let proc = desktop("engines");
        let games = proc.0.join("games");
        fs::create_dir_all(games.join("Unity_Data")).unwrap();
        fs::write(games.join("Godot.pck"), "").unwrap();
        let found = |name: &str| {
            proc.add(500, &[&format!("./{name}")], &[], 8, 100);
            std::os::unix::fs::symlink(games.join(name), proc.0.join("500/exe")).unwrap();
            proc.probe().find_any(&[], false).is_some()
        };
        for name in [
            "Unity.x86_64",
            "Godot.x86_64",
            "Game-Linux-Shipping",
            "osu!",
            "RetroArch",
        ] {
            assert!(found(name), "{name}");
        }
        for name in ["tool.x86_64", "Unity", "osu", "retroarch-helper"] {
            assert!(!found(name), "{name}");
        }
    }

    #[test]
    fn steam_evidence_expires_with_its_launch() {
        let proc = desktop("expire");
        proc.add(599, LAUNCH, APP, 9, 1)
            .add(600, &["/games/game.x86_64"], APP, 10, 500)
            .add(700, &["Z:\\g\\Plain.exe"], &[], 10, 9_000_000);
        let mut probe = proc.probe();
        assert_eq!(
            probe.find_any(&[], false),
            Some(600),
            "launch outranks size"
        );
        // A different launch reusing the reaper's PID does not keep the native match alive.
        proc.add(599, &["reaper", "SteamLaunch", "AppId=77"], APP, 50, 1);
        assert_eq!(probe.find_any(&[], false), Some(700));
        proc.remove(599);
        proc.remove(700);
        assert_eq!(probe.find_any(&[], false), None, "stale native match");
    }

    #[test]
    fn exec_refreshes_executable_without_changing_session_identity() {
        let proc = desktop("exec-name");
        proc.add(599, LAUNCH, APP, 9, 1)
            .add(600, &["/games/launcher"], APP, 10, 500);
        let mut probe = proc.probe();
        let pid = probe.find_any(&[], false).unwrap();
        let first = probe.identify(pid).unwrap();
        proc.add(600, &["/games/actual"], APP, 10, 500);
        let pid = probe.find_any(&[], false).unwrap();
        let game = probe.identify(pid).unwrap();
        assert_eq!(first.key(), game.key());
        assert_eq!(game.exe, "actual");
    }

    #[test]
    fn cached_steam_match_rechecks_environment_after_exec() {
        let proc = desktop("exec");
        proc.add(599, LAUNCH, APP, 9, 1)
            .add(600, &["/games/game.x86_64"], APP, 10, 500);
        let mut probe = proc.probe();
        assert_eq!(probe.find_any(&[], false), Some(600));
        // Same PID and start time, but the new image carries a different app ID.
        proc.add(600, &["/games/game.x86_64"], &["SteamAppId=77"], 10, 500);
        assert_eq!(probe.find_any(&[], false), None);
    }

    #[test]
    fn proton_game_falls_back_to_wine_evidence_when_launch_ends() {
        let proc = desktop("proton");
        proc.add(599, LAUNCH, APP, 9, 1)
            .add(800, &["Z:\\g\\Proton.exe"], APP, 10, 10);
        let mut probe = proc.probe();
        assert_eq!(probe.find_any(&[], false), Some(800));
        proc.remove(599);
        assert_eq!(probe.find_any(&[], false), Some(800));
        proc.remove(800);
        assert_eq!(probe.find_any(&[], false), None);
    }

    #[test]
    fn ranking_and_cache_are_stable() {
        let proc = desktop("rank");
        proc.add(900, &["Z:\\a\\Small.exe"], &[], 10, 1000)
            .add(902, &["Z:\\c\\Twin.exe"], &[], 10, 5000)
            .add(901, &["Z:\\b\\Big.exe"], &[], 10, 5000);
        let mut probe = proc.probe();
        assert_eq!(
            probe.find_any(&[], false),
            Some(901),
            "larger rss, then lower PID"
        );
        proc.add(903, &["Z:\\d\\Huge.exe"], &[], 11, 9_000_000);
        let mut scanning = probe.for_background_scan();
        assert_eq!(
            scanning.find_any(&[], false),
            Some(901),
            "worker keeps the cached game"
        );
        assert_eq!(
            probe.find_any(&[], false),
            Some(901),
            "a simultaneous record-start keeps the cached game too"
        );
        proc.add(901, &["Z:\\b\\Big.exe"], &[], 99, 5000);
        assert_eq!(
            probe.find_any(&[], false),
            Some(903),
            "reused PID triggers a rescan"
        );
    }

    #[test]
    fn a_game_replaces_the_launcher_that_stays_open_after_two_reviews() {
        let proc = desktop("launcher");
        proc.add(500, &["Z:\\g\\Launcher.exe"], &[], 8, 1000);
        let mut probe = proc.probe();
        let start = Instant::now();
        let at = |n: u32| start + REVIEW * n;
        assert_eq!(probe.find_any_at(&[], false, start), Some(500));
        // Not clearly larger: never replaces it.
        proc.add(501, &["Z:\\g\\Helper.exe"], &[], 9, 1500);
        for n in 1..4 {
            assert_eq!(probe.find_any_at(&[], false, at(n)), Some(500));
        }
        proc.add(600, &["Z:\\g\\Game.exe"], &[], 9, 9_000_000);
        for n in 4..7 {
            assert_eq!(probe.find_any_at(&[], true, at(n)), Some(500), "held");
        }
        assert_eq!(probe.find_any_at(&[], false, at(7)), Some(500));
        assert_eq!(probe.find_any_at(&[], false, at(7)), Some(500), "not due");
        // The pending challenger survives the trip through a background worker.
        let mut worker = probe.for_background_scan();
        assert_eq!(worker.find_any_at(&[], false, at(8)), Some(600));
        assert_eq!(worker.find_any_at(&[], false, at(9)), Some(600));
    }

    #[test]
    fn a_steam_game_is_not_replaced_by_a_larger_process_without_a_launch() {
        let proc = desktop("launch-review");
        proc.add(599, LAUNCH, APP, 9, 1)
            .add(600, &["/games/game.x86_64"], APP, 10, 500);
        let mut probe = proc.probe();
        let start = Instant::now();
        assert_eq!(probe.find_any_at(&[], false, start), Some(600));
        proc.add(700, &["Z:\\g\\Other.exe"], &[], 10, 9_000_000);
        for n in 1..4 {
            assert_eq!(probe.find_any_at(&[], false, start + REVIEW * n), Some(600));
        }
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
        assert_eq!(probe.find_any(&[], false), Some(600));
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
        path::Path,
    };

    fn with_log(name: &str, check: impl FnOnce(&Path, &mut fs::File)) {
        let path = std::env::temp_dir().join(format!("vitals-log-{name}-{}", std::process::id()));
        let mut writer = OpenOptions::new()
            .append(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        check(&path, &mut writer);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn recording_resets_reported_statistics_but_preserves_resolution() {
        with_log("preview", |path, writer| {
            let mut tail = FrameTail::default();
            for history in ["1 300 300 - - 0", "# second 1 fps 3 dt 300 300 300 300"] {
                writeln!(
                    writer,
                    "# ==== session\n# context sr 800x600 -> 1600x1200\n{history}"
                )
                .unwrap();
                assert_eq!(tail.sample(path).unwrap().peak_ms, Some(300.));
                tail.collect_raw(true);
                assert!(tail.sample(path).is_none(), "history cannot be a fallback");
                assert!(tail.health().last_ok.is_none());
                writeln!(writer, "2 310 10 - - 0").unwrap();
                let observed = tail.sample(path).unwrap();
                assert_eq!(observed.render, 100.);
                assert_eq!(observed.peak_ms, Some(10.));
                assert_eq!(observed.p95_ms, Some(10.));
                assert_eq!(observed.sr_res, Some((800, 600)));
                assert_eq!(observed.out_res, Some((1600, 1200)));
                assert_eq!(tail.new_frame_times(), [10.]);
                tail.collect_raw(false);
            }
        });
    }

    #[test]
    fn recording_skips_preexisting_rows_and_partial_lines() {
        with_log("boundary", |path, writer| {
            let mut tail = FrameTail::default();
            assert!(tail.sample(path).is_none());
            // Land between the initial read and start, leaving one line half-written.
            write!(writer, "1 100 100 - - 0\n2 200 10").unwrap();
            tail.collect_raw(true);
            writeln!(writer, "0 - - 0\n3 210 10 - - 0").unwrap();
            let sample = tail.sample(path).unwrap();
            assert_eq!(sample.peak_ms, Some(10.));
            assert_eq!(tail.new_frame_times(), [10.]);
            tail.collect_raw(false);
            write!(writer, "4 300 90").unwrap();
            tail.sample(path).unwrap();
            tail.collect_raw(true);
            writeln!(writer, " - - 0\n5 311 11 - - 0").unwrap();
            tail.sample(path).unwrap();
            assert_eq!(tail.new_frame_times(), [11.]);
        });
    }

    #[test]
    fn same_length_rewrite_resets_cached_frames_and_partial() {
        with_log("equal", |path, writer| {
            let mut tail = FrameTail::default();
            write!(writer, "1 50 50 - - 2\n2 60 10 - - 2").unwrap();
            assert_eq!(tail.sample(path).unwrap().render, 20.);
            tail.collect_raw(true);
            fs::write(path, "1 20 20 - - 0\n2 40 20 - - 0").unwrap();
            let rewritten = tail.sample(path).unwrap();
            assert_eq!(rewritten.render, 50.);
            assert_eq!(rewritten.generated, None);
            assert_eq!(tail.new_frame_times(), [20.]);
            writeln!(writer).unwrap();
            tail.sample(path).unwrap();
            assert_eq!(tail.new_frame_times(), [20.]);
            assert_eq!(tail.sample(path).unwrap().batch_peak_ms, None);
            assert!(tail.new_frame_times().is_empty());
        });
    }

    #[test]
    fn cache_preserves_diagnostics_without_replaying_peaks() {
        with_log("cache", |path, writer| {
            let mut tail = FrameTail::default();
            writeln!(writer, "1 10 10 - - 0").unwrap();
            assert_eq!(tail.sample(path).unwrap().batch_peak_ms, Some(10.));
            let observed = tail.health().last_ok;
            assert!(observed.is_some());
            assert_eq!(tail.sample(path).unwrap().batch_peak_ms, None);
            writeln!(writer, "# context sr 800x600 -> 1600x1200").unwrap();
            write!(writer, "2 30 20 {}", " ".repeat(256)).unwrap();
            let context = tail.sample(path).unwrap();
            assert_eq!(context.sr_res, Some((800, 600)));
            assert_eq!(context.batch_peak_ms, None);
            assert_eq!(tail.sample(path).unwrap().average_ms, 10.);
            assert_eq!(tail.health().last_ok, observed);
            writeln!(writer, "- - 0").unwrap();
            assert_eq!(tail.sample(path).unwrap().average_ms, 15.);
        });
    }

    #[test]
    fn first_append_to_an_empty_log_can_exceed_the_initial_tail() {
        with_log("bulk", |path, writer| {
            let mut tail = FrameTail::default();
            assert!(tail.sample(path).is_none());
            tail.collect_raw(true);
            let rows = "1 10 10 - - 0\n".repeat(2000);
            assert!(rows.len() as u64 > super::TAIL);
            writer.write_all(rows.as_bytes()).unwrap();
            tail.sample(path).unwrap();
            assert_eq!(tail.new_frame_times().len(), 2000);
        });
    }

    #[test]
    fn percentiles_use_one_based_nearest_rank() {
        with_log("quantiles", |path, writer| {
            let mut tail = FrameTail::default();
            for n in 1..=100 {
                writeln!(writer, "{n} {n} {n} - - 0").unwrap();
                let (median, p95, p99) = match n {
                    1 => (1., 1., 1.),
                    20 => (10., 19., 20.),
                    21 => (11., 20., 21.),
                    100 => (50., 95., 99.),
                    _ => continue,
                };
                let sample = tail.sample(path).unwrap();
                assert_eq!(sample.p50_ms, Some(median));
                assert_eq!(sample.p95_ms, Some(p95));
                assert_eq!(sample.low_1pct_fps, Some(1000. / p99));
            }
        });
    }

    #[test]
    fn percentiles_cover_ten_seconds_while_the_rate_follows_the_last() {
        with_log("stats-window", |path, file| {
            let mut tail = FrameTail::default();
            let (mut t, mut n) = (0., 0);
            let mut second = |tail: &mut FrameTail, spike: bool| {
                for i in 0..50 {
                    n += 1;
                    let dt = if spike && i == 0 { 100. } else { 20. };
                    t += 20.;
                    writeln!(file, "{n} {t} {dt} - - 0").unwrap();
                }
                tail.sample(path).unwrap()
            };
            for _ in 0..5 {
                second(&mut tail, false);
            }
            second(&mut tail, true);
            for _ in 0..2 {
                second(&mut tail, false);
            }
            // One slow frame in 400 is a peak, not the 1% low.
            let sample = second(&mut tail, false);
            assert_eq!(sample.peak_ms, Some(100.));
            assert_eq!(sample.low_1pct_fps, Some(50.));
            assert!((sample.render - 50.).abs() < 0.01, "rate stays recent");
            for _ in 0..8 {
                second(&mut tail, false);
            }
            assert_eq!(
                second(&mut tail, false).peak_ms,
                Some(20.),
                "spike aged out"
            );
        });
    }

    #[test]
    fn summaries_do_not_invent_a_peak_or_p99() {
        with_log("summary", |path, writer| {
            let mut tail = FrameTail::default();
            writeln!(writer, "# second 1 fps 60").unwrap();
            let sample = tail.sample(path).unwrap();
            assert_eq!(sample.render, 60.);
            assert_eq!(sample.peak_ms, None);
            assert_eq!(sample.batch_peak_ms, None);
            assert_eq!(sample.low_1pct_fps, None);
            assert!(tail.health().last_ok.is_some());
            writeln!(writer, "# second 2 fps 60 dt 16.667 16 17 24").unwrap();
            let sample = tail.sample(path).unwrap();
            assert_eq!(sample.peak_ms, Some(24.));
            assert_eq!(sample.low_1pct_fps, None);
        });
    }

    #[test]
    fn frame_row_cap_waits_for_a_new_summary() {
        with_log("cap-transition", |path, writer| {
            let mut tail = FrameTail::default();
            writeln!(writer, "# second 1 fps 20 dt 50 50 50 50").unwrap();
            assert_eq!(tail.sample(path).unwrap().peak_ms, Some(50.));
            writeln!(writer, "2 60 10 - - 0\n# cap: frame rows stop at frame 2").unwrap();
            assert!(
                tail.sample(path).is_none(),
                "do not replay the pre-cap summary"
            );
            assert!(
                tail.sample(path).is_none(),
                "do not cache the pre-cap summary"
            );
            writeln!(writer, "# second 2 fps 100 dt 10 10 10 10").unwrap();
            let sample = tail.sample(path).unwrap();
            assert_eq!(sample.render, 100.);
            assert_eq!(sample.batch_peak_ms, Some(10.));
        });
    }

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
        assert!(tail.sample(&path).is_none(), "no current frame yet");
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
        assert!(
            late.sample(&path).is_none(),
            "history must not become reported FPS"
        );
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
        assert_eq!(capped.peak_ms, Some(22.5));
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
        assert_eq!(next.peak_ms, Some(24.0));
        assert_eq!(next.batch_peak_ms, Some(24.0));
        assert_eq!(next.fg_ms, None);
        assert_eq!(next.fg_factor, None);

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn stale_history_is_not_recorded() {
        use std::time::{Duration, SystemTime};
        let p = std::env::temp_dir().join(format!("vm-review-stale-{}", std::process::id()));
        let mut writer = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&p)
            .unwrap();
        writeln!(writer, "1 100 100 - - 0").unwrap();
        writer
            .set_modified(SystemTime::now() - Duration::from_secs(10))
            .unwrap();
        let mut t = FrameTail::default();
        assert!(t.sample(&p).is_none());
        t.collect_raw(true);
        writeln!(writer, "2 110 10 - - 0").unwrap();
        let _ = t.sample(&p);
        fs::remove_file(&p).unwrap();
        assert_eq!(t.new_frame_times(), [10.0]);
    }

    #[test]
    fn same_inode_rewritten_between_ticks() {
        let p = std::env::temp_dir().join(format!("vm-review-rewrite-{}", std::process::id()));
        let mut writer = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&p)
            .unwrap();
        writeln!(writer, "1 100 100 - - 0").unwrap();
        let mut t = FrameTail::default();
        t.sample(&p).unwrap();
        t.collect_raw(true);
        fs::write(&p, "1 10 10 - - 0\n2 20 10 - - 0\n").unwrap();
        let next = t.sample(&p);
        fs::remove_file(&p).unwrap();
        assert_eq!(next.map(|f| f.render), Some(100.0));
        assert_eq!(t.new_frame_times(), [10.0, 10.0]);
    }
}
