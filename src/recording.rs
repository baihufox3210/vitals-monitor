//! Standalone, explicit opt-in session recording.
//!
//! One [`Recorder`] holds at most one active session. Nothing is recorded until `start()`;
//! the integration decides what to feed. **Never feed preview/demo data** (rows with
//! `Sample::preview` set are refused as a safety net, raw frame times have no such flag).
//!
//! Output, under `$XDG_STATE_HOME/vitals-monitor/sessions` (fallback `~/.local/state/...`):
//! * `<UTC stamp>-<game slug>[-N].csv`, created with `create_new`, mode 0600, one row per
//!   accepted sample, written straight to the file (no user-space buffering) so a crash or
//!   write error leaves every earlier row intact;
//! * `<same stem>.summary.json`, written atomically by `finish()`.
//!
//! CSV columns: `elapsed_ms,game,pid,native_fps,output_fps,output_source,frame_mean_ms,
//! frame_p95_ms,frame_peak_ms,frame_stats_source,frame_samples`. Missing metrics are empty
//! cells. `output_source` is `gnumon` or `ngx_estimate`. `frame_stats_source` says where the
//! three frame-time cells came from:
//! * `raw`: computed from raw frame times fed via `frame_times()` since the previous row
//!   (mean/peak exact, P95 approximate, see below); `frame_samples` is that count;
//! * `reported`: caller-supplied window values (e.g. a rolling 30 s figure) copied verbatim;
//!   these are NOT per-interval or whole-session values.
//!
//! The summary's `frame_time.p95_ms_approx` exists only when raw frame times were supplied
//! (`p95_basis = "raw_batch_histogram"`): a fixed 600-bucket log histogram (~2% relative
//! error, ~5 KB, bounded regardless of session length). Rolling/reported P95 values are never
//! aggregated into a session P95. FPS min/max/`mean_of_samples` describe the recorded sample
//! rows (an unweighted mean of rows), not every frame.
use serde::Serialize;
use std::{
    env,
    fmt::{self, Write as _},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const CSV_HEADER: &str = "elapsed_ms,game,pid,native_fps,output_fps,output_source,frame_mean_ms,frame_p95_ms,frame_peak_ms,frame_stats_source,frame_samples\n";
pub const MIN_INTERVAL: Duration = Duration::from_millis(250);
pub const MAX_INTERVAL: Duration = Duration::from_secs(60);
pub const MAX_SAMPLES_LIMIT: usize = 1_000_000;

#[derive(Debug)]
pub enum RecordingError {
    AlreadyActive,
    NotActive,
    /// An earlier write failed; the session keeps its partial CSV. Call `finish()`.
    Failed(String),
    Io(io::Error),
}

impl fmt::Display for RecordingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyActive => f.write_str("a recording is already active"),
            Self::NotActive => f.write_str("no recording is active"),
            Self::Failed(m) => write!(f, "recording failed earlier: {m}"),
            Self::Io(e) => write!(f, "recording I/O error: {e}"),
        }
    }
}

impl std::error::Error for RecordingError {}

impl From<io::Error> for RecordingError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Which pipeline produced the output FPS.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputSource {
    Gnumon,
    NgxEstimate,
}

impl OutputSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gnumon => "gnumon",
            Self::NgxEstimate => "ngx_estimate",
        }
    }
}

#[derive(Clone, Debug)]
pub struct RecordingOptions {
    /// Display label (CSV `game` column, filename slug).
    pub game: Option<String>,
    /// Opaque identity used by `Recorder::game_changed` (e.g. `"app:1234"` / `"exe:foo.exe"`).
    pub game_key: Option<String>,
    pub pid: Option<u32>,
    pub steam_app_id: Option<u32>,
    /// Minimum spacing between rows; clamped to 250 ms..=60 s.
    pub interval: Duration,
    /// Row cap; clamped to 1..=1,000,000. Further samples are skipped and flagged `truncated`.
    pub max_samples: usize,
    /// Output directory override (default: XDG state sessions dir).
    pub dir: Option<PathBuf>,
}

impl Default for RecordingOptions {
    fn default() -> Self {
        Self {
            game: None,
            game_key: None,
            pid: None,
            steam_app_id: None,
            interval: Duration::from_secs(1),
            max_samples: 43_200,
            dir: None,
        }
    }
}

/// One observation. Every metric is optional; missing or invalid (NaN/inf/negative) values
/// become empty cells.
#[derive(Clone, Debug, Default)]
pub struct Sample {
    pub pid: Option<u32>,
    pub native_fps: Option<f64>,
    pub output_fps: Option<f64>,
    pub output_source: Option<OutputSource>,
    /// Caller-supplied window values in ms, used only when no raw frame times arrived in the
    /// interval. Labelled `reported` in the CSV.
    pub reported_mean_ms: Option<f64>,
    pub reported_p95_ms: Option<f64>,
    pub reported_peak_ms: Option<f64>,
    /// Preview/demo data: refused, never written.
    pub preview: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleOutcome {
    Written,
    SkippedInterval,
    SkippedPreview,
    /// `max_samples` reached.
    SkippedFull,
}

#[derive(Clone, Debug, Serialize)]
pub struct RecordingStatus {
    pub csv_path: String,
    pub game: Option<String>,
    pub elapsed_ms: u64,
    pub samples: u64,
    pub truncated: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Default)]
pub struct Stat {
    pub count: u64,
    pub min: Option<f64>,
    pub max: Option<f64>,
    /// Unweighted mean of the recorded rows.
    pub mean_of_samples: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Default)]
pub struct SourceCounts {
    pub gnumon: u64,
    pub ngx_estimate: u64,
    pub unknown: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct FrameTimeSummary {
    /// Raw frame times accepted via `frame_times()`.
    pub raw_frames: u64,
    pub mean_ms: Option<f64>,
    pub max_ms: Option<f64>,
    /// Whole-session P95 from raw frames only; `None` when none were supplied.
    pub p95_ms_approx: Option<f64>,
    /// `"raw_batch_histogram"` or `"unavailable"`.
    pub p95_basis: &'static str,
    /// Largest caller-reported peak seen in rows (a true max of reported peaks).
    pub reported_peak_ms_max: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RecordingSummary {
    /// `"completed"` or `"error"` (partial data kept).
    pub status: &'static str,
    pub error: Option<String>,
    pub truncated: bool,
    pub csv_path: String,
    /// `None` if the summary file could not be written (see `summary_error`).
    pub summary_path: Option<String>,
    pub summary_error: Option<String>,
    pub game: Option<String>,
    pub pid: Option<u32>,
    pub steam_app_id: Option<u32>,
    pub started_unix_ms: u64,
    pub duration_ms: u64,
    pub samples: u64,
    pub interval_ms: u64,
    /// `"gnumon"`, `"ngx_estimate"`, `"mixed"`, or `None` when no row had a source.
    pub output_source: Option<&'static str>,
    pub output_source_rows: SourceCounts,
    pub native_fps: Stat,
    pub output_fps: Stat,
    pub frame_time: FrameTimeSummary,
}

// ---- bounded log histogram ------------------------------------------------------------------

const BUCKETS: usize = 600;
const H_MIN: f64 = 0.05; // ms, upper edge of bucket 0
const H_RATIO: f64 = 1.02;

struct Hist {
    counts: Vec<u64>,
    total: u64,
    sum: f64,
    max: f64,
}

impl Hist {
    fn new() -> Self {
        Self {
            counts: vec![0; BUCKETS],
            total: 0,
            sum: 0.0,
            max: 0.0,
        }
    }

    fn clear(&mut self) {
        self.counts.fill(0);
        self.total = 0;
        self.sum = 0.0;
        self.max = 0.0;
    }

    fn add(&mut self, v: f64) {
        let i = if v <= H_MIN {
            0
        } else {
            (((v / H_MIN).ln() / H_RATIO.ln()).ceil() as usize).min(BUCKETS - 1)
        };
        self.counts[i] += 1;
        self.total += 1;
        self.sum += v;
        self.max = self.max.max(v);
    }

    fn mean(&self) -> Option<f64> {
        // f64 division by zero yields NaN without panicking; the condition discards it.
        (self.total > 0).then_some(self.sum / self.total as f64)
    }

    /// Upper edge of the bucket holding the quantile, clamped to the true max. A quantile in
    /// the final (overflow) bucket returns the observed max, a conservative upper bound.
    fn quantile(&self, q: f64) -> Option<f64> {
        if self.total == 0 {
            return None;
        }
        let rank = ((q * self.total as f64).ceil() as u64).clamp(1, self.total);
        let mut seen = 0;
        for (i, c) in self.counts.iter().enumerate() {
            seen += c;
            if seen >= rank {
                return Some(match i {
                    // Finite bins: upper edge, never above the observed max.
                    i if i < BUCKETS - 1 => (H_MIN * H_RATIO.powi(i as i32)).min(self.max),
                    // Final bin also holds every overflow value: report the observed max.
                    _ => self.max,
                });
            }
        }
        Some(self.max)
    }
}

fn valid(v: Option<f64>) -> Option<f64> {
    v.filter(|x| x.is_finite() && *x >= 0.0)
}

#[derive(Default)]
struct Running {
    count: u64,
    min: f64,
    max: f64,
    sum: f64,
}

impl Running {
    fn add(&mut self, v: f64) {
        if self.count == 0 {
            self.min = v;
            self.max = v;
        } else {
            self.min = self.min.min(v);
            self.max = self.max.max(v);
        }
        self.count += 1;
        self.sum += v;
    }
    fn stat(&self) -> Stat {
        Stat {
            count: self.count,
            min: (self.count > 0).then_some(self.min),
            max: (self.count > 0).then_some(self.max),
            mean_of_samples: (self.count > 0).then_some(self.sum / self.count as f64),
        }
    }
}

// ---- session --------------------------------------------------------------------------------

struct Session {
    file: File,
    csv_path: PathBuf,
    opts: RecordingOptions,
    started: Instant,
    started_unix_ms: u64,
    samples: u64,
    last_row: Option<Duration>,
    truncated: bool,
    failed: Option<String>,
    native: Running,
    output: Running,
    sources: SourceCounts,
    reported_peak_max: Option<f64>,
    all: Hist,
    window: Hist,
}

impl Session {
    fn push(&mut self, elapsed: Duration, s: &Sample) -> Result<SampleOutcome, RecordingError> {
        if let Some(m) = &self.failed {
            return Err(RecordingError::Failed(m.clone()));
        }
        if s.preview {
            return Ok(SampleOutcome::SkippedPreview);
        }
        if self.samples as usize >= self.opts.max_samples {
            self.truncated = true;
            return Ok(SampleOutcome::SkippedFull);
        }
        if self
            .last_row
            .is_some_and(|last| elapsed < last + self.opts.interval)
        {
            return Ok(SampleOutcome::SkippedInterval);
        }

        let native = valid(s.native_fps);
        let output = valid(s.output_fps);
        let (mean, p95, peak, src, count) = if self.window.total > 0 {
            (
                self.window.mean(),
                self.window.quantile(0.95),
                Some(self.window.max),
                "raw",
                Some(self.window.total),
            )
        } else {
            let (m, p, k) = (
                valid(s.reported_mean_ms),
                valid(s.reported_p95_ms),
                valid(s.reported_peak_ms),
            );
            let any = m.is_some() || p.is_some() || k.is_some();
            (m, p, k, if any { "reported" } else { "" }, None)
        };

        let mut row = String::with_capacity(128);
        let _ = write!(row, "{},", elapsed.as_millis());
        row.push_str(&csv_text(self.opts.game.as_deref().unwrap_or("")));
        row.push(',');
        if let Some(pid) = s.pid.or(self.opts.pid) {
            let _ = write!(row, "{pid}");
        }
        row.push(',');
        row.push_str(&num(native, 2));
        row.push(',');
        row.push_str(&num(output, 2));
        row.push(',');
        row.push_str(s.output_source.map_or("", OutputSource::as_str));
        for v in [mean, p95, peak] {
            row.push(',');
            row.push_str(&num(v, 3));
        }
        row.push(',');
        row.push_str(src);
        row.push(',');
        if let Some(c) = count {
            let _ = write!(row, "{c}");
        }
        row.push('\n');

        // A single write_all per row; no buffering, so earlier rows are already in the file.
        if let Err(e) = self.file.write_all(row.as_bytes()) {
            self.failed = Some(e.to_string());
            return Err(RecordingError::Io(e));
        }

        self.samples += 1;
        self.last_row = Some(elapsed);
        if let Some(v) = native {
            self.native.add(v);
        }
        if let Some(v) = output {
            self.output.add(v);
        }
        match s.output_source {
            Some(OutputSource::Gnumon) => self.sources.gnumon += 1,
            Some(OutputSource::NgxEstimate) => self.sources.ngx_estimate += 1,
            None => self.sources.unknown += 1,
        }
        if let Some(p) = valid(s.reported_peak_ms) {
            self.reported_peak_max = Some(self.reported_peak_max.map_or(p, |m| m.max(p)));
        }
        self.window.clear();
        Ok(SampleOutcome::Written)
    }

    fn frame_times(&mut self, ms: &[f64]) -> usize {
        if self.failed.is_some() {
            return 0;
        }
        let mut n = 0;
        for &v in ms.iter().filter(|v| v.is_finite() && **v > 0.0) {
            self.all.add(v);
            self.window.add(v);
            n += 1;
        }
        n
    }

    fn status(&self) -> RecordingStatus {
        RecordingStatus {
            csv_path: lossy(&self.csv_path),
            game: self.opts.game.clone(),
            elapsed_ms: self.started.elapsed().as_millis() as u64,
            samples: self.samples,
            truncated: self.truncated,
            error: self.failed.clone(),
        }
    }

    fn finish(&self, elapsed: Duration) -> RecordingSummary {
        let duration_ms = elapsed.as_millis() as u64;
        let mut error = self.failed.clone();
        if let Err(e) = self.file.sync_all() {
            error.get_or_insert_with(|| e.to_string());
        }
        let source = match (self.sources.gnumon > 0, self.sources.ngx_estimate > 0) {
            (true, true) => Some("mixed"),
            (true, false) => Some("gnumon"),
            (false, true) => Some("ngx_estimate"),
            _ => None,
        };
        let have_raw = self.all.total > 0;
        let summary_file = summary_path_for(&self.csv_path);
        let mut summary = RecordingSummary {
            status: if error.is_some() {
                "error"
            } else {
                "completed"
            },
            error,
            truncated: self.truncated,
            csv_path: lossy(&self.csv_path),
            summary_path: Some(lossy(&summary_file)),
            summary_error: None,
            game: self.opts.game.clone(),
            pid: self.opts.pid,
            steam_app_id: self.opts.steam_app_id,
            started_unix_ms: self.started_unix_ms,
            duration_ms,
            samples: self.samples,
            interval_ms: self.opts.interval.as_millis() as u64,
            output_source: source,
            output_source_rows: self.sources.clone(),
            native_fps: self.native.stat(),
            output_fps: self.output.stat(),
            frame_time: FrameTimeSummary {
                raw_frames: self.all.total,
                mean_ms: self.all.mean(),
                max_ms: have_raw.then_some(self.all.max),
                p95_ms_approx: self.all.quantile(0.95),
                p95_basis: if have_raw {
                    "raw_batch_histogram"
                } else {
                    "unavailable"
                },
                reported_peak_ms_max: self.reported_peak_max,
            },
        };
        if let Err(e) = write_summary(&summary_file, &summary) {
            summary.status = "error";
            summary.summary_path = None;
            summary.summary_error = Some(e.to_string());
        }
        summary
    }
}

/// A detached session, with at most one writer per HUD. Readers never take a lock
/// held during I/O. On normal shutdown wait for the in-flight rename before exiting.
pub struct Finalization {
    result: Arc<OnceLock<RecordingSummary>>,
    worker: Option<JoinHandle<()>>,
}

impl Finalization {
    fn start(session: Session) -> Self {
        let elapsed = session.started.elapsed();
        let result = Arc::new(OnceLock::new());
        let session = Arc::new(session);
        let writer = Arc::clone(&session);
        let output = Arc::clone(&result);
        let worker = thread::Builder::new()
            .name("vitals-summary".into())
            .spawn(move || {
                output.get_or_init(|| writer.finish(elapsed));
            })
            .ok();
        if worker.is_none() {
            // A thread allocation failure must not discard the user's session.
            result.get_or_init(|| session.finish(elapsed));
        }
        Self { result, worker }
    }

    pub fn summary(&self) -> Option<&RecordingSummary> {
        self.result.get()
    }
}

impl Drop for Finalization {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Owner of at most one recording session. Not `Sync`-shared by design: keep it behind the
/// integration's own `Mutex`/`RefCell`. Dropping an active recorder finishes the session
/// best-effort (CSV synced, summary written).
#[derive(Default)]
pub struct Recorder {
    session: Option<Session>,
}

impl Recorder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_active(&self) -> bool {
        self.session.is_some()
    }

    pub fn status(&self) -> Option<RecordingStatus> {
        self.session.as_ref().map(Session::status)
    }

    /// Begin a session; creates the CSV (header included) and returns its path.
    pub fn start(&mut self, mut opts: RecordingOptions) -> Result<PathBuf, RecordingError> {
        if self.session.is_some() {
            return Err(RecordingError::AlreadyActive);
        }
        opts.interval = opts.interval.clamp(MIN_INTERVAL, MAX_INTERVAL);
        opts.max_samples = opts.max_samples.clamp(1, MAX_SAMPLES_LIMIT);
        opts.game = opts
            .game
            .take()
            .map(|g| g.trim().chars().take(128).collect::<String>())
            .filter(|g| !g.is_empty());
        let dir = opts.dir.clone().unwrap_or_else(default_sessions_dir);
        let started_unix_ms = unix_ms();
        let (file, csv_path) = create_csv(&dir, started_unix_ms, opts.game.as_deref())?;
        let mut session = Session {
            file,
            csv_path: csv_path.clone(),
            opts,
            started: Instant::now(),
            started_unix_ms,
            samples: 0,
            last_row: None,
            truncated: false,
            failed: None,
            native: Running::default(),
            output: Running::default(),
            sources: SourceCounts::default(),
            reported_peak_max: None,
            all: Hist::new(),
            window: Hist::new(),
        };
        if let Err(e) = session.file.write_all(CSV_HEADER.as_bytes()) {
            drop(session);
            let _ = fs::remove_file(&csv_path);
            return Err(e.into());
        }
        self.session = Some(session);
        Ok(csv_path)
    }

    /// Offer a sample; rows are rate-limited by the session interval, so this may be called
    /// at any rate.
    pub fn sample(&mut self, sample: &Sample) -> Result<SampleOutcome, RecordingError> {
        let s = self.session.as_mut().ok_or(RecordingError::NotActive)?;
        let elapsed = s.started.elapsed();
        s.push(elapsed, sample)
    }

    /// Feed raw frame times (ms) for exact mean/peak and approximate P95. Returns how many
    /// were accepted (non-finite and non-positive values are dropped); 0 when inactive.
    pub fn frame_times(&mut self, ms: &[f64]) -> usize {
        self.session.as_mut().map_or(0, |s| s.frame_times(ms))
    }

    pub fn finish_async(&mut self) -> Option<Finalization> {
        self.session.take().map(Finalization::start)
    }

    #[cfg(test)]
    fn finish(&mut self) -> Result<RecordingSummary, RecordingError> {
        let session = self.session.take().ok_or(RecordingError::NotActive)?;
        Ok(session.finish(session.started.elapsed()))
    }

    /// Call when the selected/detected game changes (`None` = no game). If the active session
    /// was started with a `game_key` that differs, hand it off for background finalization.
    pub fn game_changed(&mut self, current: Option<&str>) -> Option<Finalization> {
        let differs = self
            .session
            .as_ref()
            .and_then(|s| s.opts.game_key.as_deref())
            .is_some_and(|key| Some(key) != current);
        if differs { self.finish_async() } else { None }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if let Some(s) = self.session.take() {
            let _ = s.finish(s.started.elapsed());
        }
    }
}

// ---- helpers --------------------------------------------------------------------------------

pub fn default_sessions_dir() -> PathBuf {
    sessions_dir_from(env::var_os("XDG_STATE_HOME"), env::var_os("HOME"))
}

fn sessions_dir_from(xdg: Option<std::ffi::OsString>, home: Option<std::ffi::OsString>) -> PathBuf {
    xdg.filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(home.unwrap_or_default()).join(".local/state"))
        .join("vitals-monitor/sessions")
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn lossy(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// Fixed-precision cell; missing, non-finite or negative values give an empty cell.
fn num(v: Option<f64>, prec: usize) -> String {
    valid(v).map_or(String::new(), |v| format!("{v:.prec$}"))
}

/// RFC 4180 quoting, plus a leading `'` for cells a spreadsheet would treat as a formula.
fn csv_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    if s.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        out.push('\'');
    }
    out.push_str(s);
    if out.contains([',', '"', '\n', '\r']) || out.starts_with(' ') || out.ends_with(' ') {
        format!("\"{}\"", out.replace('"', "\"\""))
    } else {
        out
    }
}

fn slug(game: Option<&str>) -> String {
    let s: String = game
        .unwrap_or("")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let s = s
        .split('-')
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let s: String = s.chars().take(32).collect();
    if s.is_empty() { "session".into() } else { s }
}

/// (year, month, day, h, m, s) in UTC.
fn utc(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (
        y,
        m,
        d,
        (rem / 3600) as u32,
        (rem % 3600 / 60) as u32,
        (rem % 60) as u32,
    )
}

fn create_csv(dir: &Path, unix_ms: u64, game: Option<&str>) -> io::Result<(File, PathBuf)> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let (y, mo, d, h, mi, s) = utc(unix_ms / 1000);
    let stem = format!("{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}-{}", slug(game));
    for n in 0..1000 {
        let name = if n == 0 {
            format!("{stem}.csv")
        } else {
            format!("{stem}-{n}.csv")
        };
        let path = dir.join(name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(f) => return Ok((f, path)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "no free session file name",
    ))
}

fn summary_path_for(csv: &Path) -> PathBuf {
    csv.with_extension("summary.json")
}

fn write_summary(path: &Path, summary: &RecordingSummary) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(summary).map_err(io::Error::other)?;
    crate::config::write_atomic(path, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static N: AtomicU64 = AtomicU64::new(0);

    struct Dir(PathBuf);
    impl Dir {
        fn new() -> Self {
            Self(env::temp_dir().join(format!(
                "vm-rec-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            )))
        }
        fn opts(&self) -> RecordingOptions {
            RecordingOptions {
                dir: Some(self.0.join("sessions")),
                game: Some("Test Game".into()),
                pid: Some(77),
                ..Default::default()
            }
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn lines(p: &str) -> Vec<String> {
        fs::read_to_string(p)
            .unwrap()
            .lines()
            .map(String::from)
            .collect()
    }

    fn at(r: &mut Recorder, ms: u64, s: &Sample) -> Result<SampleOutcome, RecordingError> {
        r.session
            .as_mut()
            .unwrap()
            .push(Duration::from_millis(ms), s)
    }

    #[test]
    fn civil_time_and_slug() {
        assert_eq!(utc(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(utc(1_700_000_000), (2023, 11, 14, 22, 13, 20));
        assert_eq!(utc(951_782_400), (2000, 2, 29, 0, 0, 0));
        assert_eq!(slug(Some("../Wuthering Waves!/x")), "wuthering-waves-x");
        assert_eq!(slug(Some("***")), "session");
        assert_eq!(slug(None), "session");
    }

    #[test]
    fn csv_escaping() {
        assert_eq!(csv_text("plain"), "plain");
        assert_eq!(csv_text("a,b"), "\"a,b\"");
        assert_eq!(csv_text("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_text("l1\nl2"), "\"l1\nl2\"");
        assert_eq!(csv_text("=1+1"), "'=1+1");
        assert_eq!(csv_text(" pad"), "\" pad\"");
        assert_eq!(num(Some(f64::NAN), 2), "");
        assert_eq!(num(Some(f64::INFINITY), 2), "");
        assert_eq!(num(Some(-1.0), 2), "");
        assert_eq!(num(None, 2), "");
        assert_eq!(num(Some(59.994), 2), "59.99");
    }

    #[test]
    fn records_rows_summary_and_files() {
        let d = Dir::new();
        let mut r = Recorder::new();
        assert!(matches!(
            r.sample(&Sample::default()),
            Err(RecordingError::NotActive)
        ));
        assert!(matches!(r.finish(), Err(RecordingError::NotActive)));
        let path = r.start(d.opts()).unwrap();
        assert!(matches!(
            r.start(d.opts()),
            Err(RecordingError::AlreadyActive)
        ));
        assert!(path.starts_with(d.0.join("sessions")));

        let gn = Sample {
            native_fps: Some(60.0),
            output_fps: Some(120.0),
            output_source: Some(OutputSource::Gnumon),
            reported_mean_ms: Some(8.0),
            reported_p95_ms: Some(9.5),
            reported_peak_ms: Some(20.0),
            ..Default::default()
        };
        assert_eq!(at(&mut r, 0, &gn).unwrap(), SampleOutcome::Written);
        assert_eq!(
            at(&mut r, 500, &gn).unwrap(),
            SampleOutcome::SkippedInterval
        );
        let prev = Sample {
            preview: true,
            native_fps: Some(1.0),
            ..Default::default()
        };
        assert_eq!(
            at(&mut r, 1000, &prev).unwrap(),
            SampleOutcome::SkippedPreview
        );
        let ngx = Sample {
            native_fps: Some(30.0),
            output_source: Some(OutputSource::NgxEstimate),
            pid: Some(99),
            ..Default::default()
        };
        assert_eq!(at(&mut r, 1000, &ngx).unwrap(), SampleOutcome::Written);
        assert_eq!(r.frame_times(&[10.0, 20.0, f64::NAN, -1.0, 0.0]), 2);
        assert_eq!(
            at(&mut r, 2000, &Sample::default()).unwrap(),
            SampleOutcome::Written
        );
        // window consumed: next row has no raw stats
        assert_eq!(
            at(&mut r, 3000, &Sample::default()).unwrap(),
            SampleOutcome::Written
        );

        let s = r.finish().unwrap();
        assert!(!r.is_active());
        let l = lines(&s.csv_path);
        assert_eq!(format!("{}\n", l[0]), CSV_HEADER);
        assert_eq!(
            l[1],
            "0,Test Game,77,60.00,120.00,gnumon,8.000,9.500,20.000,reported,"
        );
        assert_eq!(l[2], "1000,Test Game,99,30.00,,ngx_estimate,,,,,");
        assert_eq!(l[3], "2000,Test Game,77,,,,15.000,20.000,20.000,raw,2");
        assert_eq!(l[4], "3000,Test Game,77,,,,,,,,");
        assert_eq!(l.len(), 5);

        assert_eq!(s.status, "completed");
        assert_eq!(s.samples, 4);
        assert_eq!(s.output_source, Some("mixed"));
        assert_eq!(s.output_source_rows.unknown, 2);
        assert_eq!(s.native_fps.mean_of_samples, Some(45.0));
        assert_eq!(s.output_fps.count, 1);
        assert_eq!(s.frame_time.raw_frames, 2);
        assert_eq!(s.frame_time.p95_basis, "raw_batch_histogram");
        assert_eq!(s.frame_time.max_ms, Some(20.0));
        assert_eq!(s.frame_time.reported_peak_ms_max, Some(20.0));
        let sp = s.summary_path.clone().unwrap();
        assert!(
            sp.ends_with(".summary.json") && sp.starts_with(s.csv_path.trim_end_matches(".csv"))
        );
        let json: serde_json::Value = serde_json::from_slice(&fs::read(&sp).unwrap()).unwrap();
        assert_eq!(json["samples"], 4);
        assert_eq!(json["frame_time"]["p95_basis"], "raw_batch_histogram");
        assert!(
            fs::read_dir(d.0.join("sessions"))
                .unwrap()
                .all(|e| { !e.unwrap().file_name().to_string_lossy().ends_with(".tmp") })
        );
    }

    #[test]
    fn p95_only_from_raw_and_is_bounded_approximation() {
        let d = Dir::new();
        let mut r = Recorder::new();
        r.start(d.opts()).unwrap();
        at(
            &mut r,
            0,
            &Sample {
                reported_p95_ms: Some(5.0),
                ..Default::default()
            },
        )
        .unwrap();
        let s = r.finish().unwrap();
        assert_eq!(s.frame_time.p95_ms_approx, None);
        assert_eq!(s.frame_time.p95_basis, "unavailable");
        assert_eq!(s.frame_time.mean_ms, None);

        let mut r = Recorder::new();
        r.start(d.opts()).unwrap();
        let v: Vec<f64> = (1..=100).map(f64::from).collect();
        r.frame_times(&v[..50]);
        r.frame_times(&v[50..]);
        let s = r.finish().unwrap();
        let p = s.frame_time.p95_ms_approx.unwrap();
        assert!((95.0..=95.0 * 1.021).contains(&p), "{p}");
        assert_eq!(s.frame_time.mean_ms, Some(50.5));
        assert_eq!(s.frame_time.max_ms, Some(100.0));
        // extreme values stay bounded
        let mut h = Hist::new();
        h.add(1e9);
        h.add(1e-9);
        assert_eq!(h.quantile(1.0), Some(1e9));
        assert_eq!(h.counts.len(), BUCKETS);
    }

    #[test]
    fn unique_files_even_in_same_second() {
        let d = Dir::new();
        let mut paths = Vec::new();
        for _ in 0..3 {
            let mut r = Recorder::new();
            paths.push(r.start(d.opts()).unwrap());
            r.finish().unwrap();
        }
        paths.sort();
        paths.dedup();
        assert_eq!(paths.len(), 3);
    }

    #[test]
    fn write_error_preserves_partial_data() {
        let d = Dir::new();
        let mut r = Recorder::new();
        let path = r.start(d.opts()).unwrap();
        let ok = Sample {
            native_fps: Some(50.0),
            ..Default::default()
        };
        at(&mut r, 0, &ok).unwrap();
        // Swap in a read-only handle so the next write fails.
        r.session.as_mut().unwrap().file = File::open(&path).unwrap();
        assert!(matches!(at(&mut r, 1000, &ok), Err(RecordingError::Io(_))));
        assert!(matches!(
            at(&mut r, 2000, &ok),
            Err(RecordingError::Failed(_))
        ));
        assert!(r.status().unwrap().error.is_some());
        let s = r.finish().unwrap();
        assert_eq!(s.status, "error");
        assert!(s.error.is_some());
        assert_eq!(s.samples, 1);
        assert_eq!(
            lines(&s.csv_path).len(),
            2,
            "header + the row written before failure"
        );
        assert!(Path::new(&s.summary_path.unwrap()).exists());
    }

    #[test]
    fn max_samples_truncates() {
        let d = Dir::new();
        let mut r = Recorder::new();
        r.start(RecordingOptions {
            max_samples: 2,
            ..d.opts()
        })
        .unwrap();
        let s = Sample::default();
        assert_eq!(at(&mut r, 0, &s).unwrap(), SampleOutcome::Written);
        assert_eq!(at(&mut r, 1000, &s).unwrap(), SampleOutcome::Written);
        assert_eq!(at(&mut r, 2000, &s).unwrap(), SampleOutcome::SkippedFull);
        let sum = r.finish().unwrap();
        assert!(sum.truncated);
        assert_eq!(sum.samples, 2);
        assert_eq!(sum.status, "completed");
    }

    #[test]
    fn interval_is_clamped() {
        let d = Dir::new();
        let mut r = Recorder::new();
        r.start(RecordingOptions {
            interval: Duration::from_millis(1),
            ..d.opts()
        })
        .unwrap();
        assert_eq!(r.session.as_ref().unwrap().opts.interval, MIN_INTERVAL);
        r.finish().unwrap();
    }

    #[test]
    fn game_change_finishes_keyed_sessions_only() {
        let d = Dir::new();
        let mut r = Recorder::new();
        r.start(RecordingOptions {
            game_key: Some("app:1".into()),
            ..d.opts()
        })
        .unwrap();
        assert!(r.game_changed(Some("app:1")).is_none());
        assert!(r.is_active());
        let mut task = r.game_changed(Some("app:2")).unwrap();
        assert!(!r.is_active());
        if let Some(worker) = task.worker.take() {
            worker.join().unwrap();
        }
        assert!(task.summary().unwrap().summary_path.is_some());
        assert!(r.game_changed(None).is_none());

        r.start(RecordingOptions {
            game_key: Some("app:1".into()),
            ..d.opts()
        })
        .unwrap();
        assert!(r.game_changed(None).is_some(), "game disappeared");

        r.start(d.opts()).unwrap(); // no key: manual session survives
        assert!(r.game_changed(Some("app:9")).is_none());
        assert!(r.is_active());
    }

    #[test]
    fn drop_finishes_active_session() {
        let d = Dir::new();
        let path = {
            let mut r = Recorder::new();
            let p = r.start(d.opts()).unwrap();
            at(
                &mut r,
                0,
                &Sample {
                    native_fps: Some(1.0),
                    ..Default::default()
                },
            )
            .unwrap();
            p
        };
        assert_eq!(lines(path.to_str().unwrap()).len(), 2);
        assert!(summary_path_for(&path).exists());
    }

    #[test]
    fn hostile_game_name_is_safe_in_path_and_csv() {
        let d = Dir::new();
        let mut r = Recorder::new();
        let path = r
            .start(RecordingOptions {
                game: Some("../../etc/\"x\",=cmd".into()),
                ..d.opts()
            })
            .unwrap();
        assert_eq!(path.parent().unwrap(), d.0.join("sessions"));
        at(&mut r, 0, &Sample::default()).unwrap();
        let s = r.finish().unwrap();
        assert!(lines(&s.csv_path)[1].starts_with("0,\"../../etc/\"\"x\"\",=cmd\","));
    }

    #[test]
    fn state_dir_follows_xdg() {
        assert_eq!(
            sessions_dir_from(Some("/s".into()), Some("/h".into())),
            PathBuf::from("/s/vitals-monitor/sessions")
        );
        assert_eq!(
            sessions_dir_from(None, Some("/h".into())),
            PathBuf::from("/h/.local/state/vitals-monitor/sessions")
        );
    }

    #[test]
    fn p95_same_frames() {
        let d = Dir::new();
        fs::create_dir_all(&d.0).unwrap();
        let p = d.0.join("timing");
        let mut rows = String::new();
        for i in 1..=19 {
            writeln!(rows, "{i} {} 10 - - 0", i * 10).unwrap();
        }
        writeln!(rows, "20 290 100 - - 0").unwrap();
        fs::write(&p, rows).unwrap();
        let hud = crate::frames::FrameTail::default()
            .sample(&p)
            .unwrap()
            .p95_ms
            .unwrap();
        let mut hist = Hist::new();
        for _ in 1..=19 {
            hist.add(10.0);
        }
        hist.add(100.0);
        let recorded = hist.quantile(0.95).unwrap();
        assert!(
            (recorded - hud).abs() <= hud * 0.021,
            "HUD {hud} ms vs recording {recorded} ms"
        );
    }

    #[test]
    fn finalizer_drains_on_shutdown_and_reports_persistence_failures() {
        let dir = Dir::new();
        let mut r = Recorder::new();
        let csv = r.start(dir.opts()).unwrap();
        let path = summary_path_for(&csv);
        let task = r.finish_async().unwrap();
        assert!(!r.is_active());
        assert!(r.finish_async().is_none());
        drop(task);
        let json: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(json["summary_path"], lossy(&path));
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let csv = r.start(dir.opts()).unwrap();
        fs::create_dir(summary_path_for(&csv)).unwrap();
        let mut task = r.finish_async().unwrap();
        if let Some(worker) = task.worker.take() {
            worker.join().unwrap();
        }
        let failed = task.summary().unwrap();
        assert_eq!(failed.status, "error");
        assert!(failed.summary_path.is_none() && failed.summary_error.is_some());
        assert!(csv.is_file());
    }
}
