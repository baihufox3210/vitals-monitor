use crate::i18n::tr;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::HashMap,
    env,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

/// Shared limit for settings and profile documents, measured after JSON encoding.
pub(crate) const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    Gpu,
    Vram,
    Cpu,
    Ram,
    GameProc,
    Disk,
    Network,
    Fps,
    FrameStats,
    Dlss,
    FrameTime,
}

impl Metric {
    pub const ALL: [Self; 11] = [
        Self::Gpu,
        Self::Vram,
        Self::Cpu,
        Self::Ram,
        Self::GameProc,
        Self::Disk,
        Self::Network,
        Self::Fps,
        Self::FrameStats,
        Self::Dlss,
        Self::FrameTime,
    ];
    pub fn title(self) -> &'static str {
        match self {
            Self::Gpu => "GPU",
            Self::Vram => "VRAM",
            Self::Cpu => "CPU",
            Self::Ram => "RAM",
            Self::GameProc => "GAME",
            Self::Disk => "DISK",
            Self::Network => "NET",
            Self::Fps => "FPS",
            Self::FrameStats => "STABILITY",
            Self::Dlss => "DLSS / FG",
            Self::FrameTime => "Frame time",
        }
    }
    /// The name in the bars and strip styles.
    pub fn short_title(self) -> &'static str {
        match self {
            Self::GameProc => tr("HUD|遊戲"),
            Self::Disk => tr("磁碟"),
            Self::Network => tr("網路"),
            Self::FrameStats => tr("穩定度"),
            Self::Dlss => "DLSS",
            Self::FrameTime => tr("影格"),
            _ => self.title(),
        }
    }
    pub fn class(self) -> &'static str {
        match self {
            Self::Gpu => "gpu",
            Self::Vram => "vram",
            Self::Cpu => "cpu",
            Self::Ram => "ram",
            Self::GameProc => "game",
            Self::Disk => "disk",
            Self::Network => "net",
            Self::Fps => "fps",
            Self::FrameStats => "frame-stats",
            Self::Dlss => "dlss",
            Self::FrameTime => "frame-time",
        }
    }

    pub fn field_defs(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Gpu => &[
                ("util", "使用率"),
                ("temp", "溫度"),
                ("clock", "核心時脈"),
                ("power", "功耗"),
                ("fan", "風扇轉速"),
            ],
            Self::Vram => &[("used", "已用 / 總容量"), ("clock", "記憶體時脈")],
            Self::Cpu => &[("usage", "使用率"), ("temp", "溫度"), ("clock", "最高時脈")],
            Self::Ram => &[("used", "已用 / 總容量"), ("swap", "Swap 用量")],
            Self::GameProc => &[
                ("cpu", "遊戲 CPU%"),
                ("ram", "遊戲記憶體"),
                ("threads", "執行緒數"),
                ("uptime", "運行時間"),
            ],
            Self::Disk => &[
                ("read", "讀取速率"),
                ("write", "寫入速率"),
                ("temp", "NVMe 溫度"),
            ],
            Self::Network => &[("rx", "下載速率"), ("tx", "上傳速率")],
            Self::Fps => &[("native", "原生 FPS"), ("output", "輸出 FPS")],
            Self::FrameStats => &[
                ("p50", "P50 中位數"),
                ("p95", "P95 幀率"),
                ("low", "低點 FPS"),
            ],
            Self::Dlss => &[
                ("sr", "SR 耗時"),
                ("fg", "FG 耗時與倍率"),
                ("res", "解析度縮放"),
            ],
            Self::FrameTime => &[
                ("avg", "平均影格時間"),
                ("graph", "30 秒波形圖"),
                ("p95", "P95 時間"),
                ("peak", "尖峰時間"),
            ],
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Field {
    pub id: String,
    pub enabled: bool,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Tile {
    pub metric: Metric,
    pub enabled: bool,
    #[serde(default)]
    pub fields: Vec<Field>,
}

impl Tile {
    pub fn default_for(metric: Metric, enabled: bool) -> Self {
        Self {
            metric,
            enabled,
            fields: metric
                .field_defs()
                .iter()
                .map(|&(id, _)| Field {
                    id: id.into(),
                    enabled: true,
                })
                .collect(),
        }
    }

    pub fn normalize_fields(&mut self) {
        let mut saved: HashMap<String, bool> =
            self.fields.drain(..).map(|f| (f.id, f.enabled)).collect();
        self.fields = self
            .metric
            .field_defs()
            .iter()
            .map(|&(id, _)| Field {
                id: id.into(),
                enabled: saved.remove(id).unwrap_or(true),
            })
            .collect();
    }

    pub fn wants_field(&self, id: &str) -> bool {
        self.enabled
            && self
                .fields
                .iter()
                .find(|f| f.id == id)
                .is_none_or(|f| f.enabled)
    }
}

/// The HUD's built-in looks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Style {
    /// The classic table without its title, in the HUD font.
    #[default]
    Standard,
    /// Loads as bars, under the frame rate.
    Bars,
    /// One line with the essentials.
    Strip,
    /// The look up to 0.5: a title, coloured names and a fixed-width font.
    Classic,
}

impl Style {
    pub const ALL: [(Self, &'static str); 4] = [
        (Self::Standard, "標準"),
        (Self::Bars, "橫條"),
        (Self::Strip, "單行"),
        (Self::Classic, "經典"),
    ];

    /// Also its name in settings files.
    pub fn class(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Bars => "bars",
            Self::Strip => "strip",
            Self::Classic => "classic",
        }
    }

    /// Whether the width setting applies; a strip is as long as what it shows.
    pub fn has_width(self) -> bool {
        self != Self::Strip
    }

    /// Whether tiles can be placed side by side.
    pub fn has_columns(self) -> bool {
        matches!(self, Self::Standard | Self::Classic)
    }
}

impl<'de> Deserialize<'de> for Style {
    /// A style from a newer version must not make the whole file unreadable.
    fn deserialize<D: serde::Deserializer<'de>>(source: D) -> Result<Self, D::Error> {
        let name = String::deserialize(source)?;
        Ok(Self::ALL
            .into_iter()
            .map(|(style, _)| style)
            .find(|style| style.class() == name)
            .unwrap_or_default())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BlacklistEntry {
    pub name: String,
    pub enabled: bool,
}

/// Bounds of [`Config::timing_log_limit_mb`] when it is on.
pub const LOG_LIMIT_MIN: u32 = 10;
pub const LOG_LIMIT_MAX: u32 = 10_000;

#[derive(Clone, Serialize, Deserialize)]
// Missing fields come from `base`, which skips the Steam library scan; `parse` only runs that scan
// when the timing path is actually absent, so an apply or preview never touches library disks.
#[serde(default = "Config::base")]
pub struct Config {
    pub tiles: Vec<Tile>,
    pub style: Style,
    pub columns: u32,
    pub width: i32,
    pub x: i32,
    pub y: i32,
    pub corner: u32,
    pub hover_hide: bool,
    pub overlay: bool,
    pub auto_show: bool,
    pub auto_detect: bool,
    pub css: String,
    pub target: String,
    // Only a missing key scans; an explicit "" is kept as the user's choice.
    #[serde(default = "discover_timing")]
    pub timing_path: String,
    /// Cut the timing log down after the game once it is larger than this; 0 never touches it.
    pub timing_log_limit_mb: u32,
    pub gnumon: String,
    #[serde(default)]
    pub blacklist: Vec<BlacklistEntry>,
    /// `GpuChoice::id` of the GPU to monitor; empty means automatic.
    pub gpu: String,
    /// A code from `i18n::LANGUAGES`; empty follows the system.
    pub language: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            timing_path: discover_timing(),
            ..Self::base()
        }
    }
}

impl Config {
    fn base() -> Self {
        Self {
            tiles: Metric::ALL
                .into_iter()
                .map(|metric| Tile::default_for(metric, true))
                .collect(),
            style: Style::default(),
            columns: 1,
            width: 440,
            x: 16,
            y: 8,
            corner: 0,
            hover_hide: true,
            overlay: false,
            auto_show: true,
            auto_detect: true,
            css: String::new(),
            target: "Client-Win64-Shipping.exe".into(),
            timing_path: String::new(),
            timing_log_limit_mb: 0,
            gnumon: env::var("HOME")
                .map(|home| format!("{home}/gnumon/build/gnumon-cli"))
                .unwrap_or_default(),
            blacklist: Vec::new(),
            gpu: String::new(),
            language: String::new(),
        }
    }
}

fn discover_timing() -> String {
    #[cfg(test)]
    tests::DISCOVERIES.with(|n| n.set(n.get() + 1));
    let home = PathBuf::from(env::var_os("HOME").unwrap_or_default());
    let data = env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"));
    let steam = data.join("Steam");
    let libraries =
        fs::read_to_string(steam.join("steamapps/libraryfolders.vdf")).unwrap_or_default();
    let roots = std::iter::once(steam).chain(libraries.lines().filter_map(|line| {
        let mut fields = line.split('"');
        fields.next()?;
        if fields.next()? != "path" {
            return None;
        }
        fields.next()?;
        Some(PathBuf::from(fields.next()?))
    }));
    let relative = "steamapps/common/Wuthering Waves/Wuthering Waves Game/Client/Binaries/Win64/dlssg_sm86/logs/frame_timing.txt";
    roots
        .map(|root| root.join(relative))
        .find(|file| file.parent().is_some_and(|p| p.is_dir()))
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Applies the saved language for messages printed before, or without, loading the settings.
/// Reads nothing else, so that it stays cheap and cannot fail on the rest of the file.
pub fn use_saved_language() {
    let saved = read_document(&config_path())
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok());
    let language = saved.as_ref().and_then(|value| value.get("language"));
    crate::i18n::set(language.and_then(Value::as_str).unwrap_or_default());
}

fn config_path() -> PathBuf {
    env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env::var_os("HOME").unwrap_or_default()).join(".config"))
        .join("vitals-monitor/settings.json")
}

fn legacy_config_path() -> PathBuf {
    env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env::var_os("HOME").unwrap_or_default()).join(".config"))
        .join("framehud/settings.json")
}

pub(crate) fn read_document(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let file = match File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(invalid("expected a regular file"));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(invalid("file exceeds 4 MiB"));
    }
    let mut raw = Vec::with_capacity(meta.len() as usize);
    // A file may grow after the metadata check.
    file.take(MAX_FILE_BYTES + 1).read_to_end(&mut raw)?;
    if raw.len() as u64 > MAX_FILE_BYTES {
        return Err(invalid("file exceeds 4 MiB"));
    }
    Ok(Some(raw))
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn known_keys() -> Vec<String> {
    match serde_json::to_value(Config::base()) {
        Ok(Value::Object(map)) => map.into_iter().map(|(key, _)| key).collect(),
        _ => Vec::new(),
    }
}

/// Editors send the original and edited layouts. The lock protects the *current* layout,
/// so a change to one switch never rolls back another switch or a concurrent reorder.
/// Older clients still send a bare array to replace the complete layout.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TilePatch {
    base: Vec<Tile>,
    draft: Vec<Tile>,
}

impl TilePatch {
    fn apply(&self, current: &mut [Tile]) -> io::Result<()> {
        // Both are complete, normalized editor snapshots. Refuse a partial or incompatible
        // snapshot rather than mistaking missing values for user edits.
        if self.base.len() != current.len() || self.draft.len() != current.len() {
            return Err(invalid("incomplete tile patch"));
        }
        for tile in current.iter_mut() {
            let lookup = |tiles: &[Tile]| tiles.iter().position(|t| t.metric == tile.metric);
            let Some((a, b)) = lookup(&self.base).zip(lookup(&self.draft)) else {
                return Err(invalid("missing or duplicate metric in tile patch"));
            };
            let (before, after) = (&self.base[a], &self.draft[b]);
            if before.enabled != after.enabled {
                tile.enabled = after.enabled;
            }
            if before.fields.len() != tile.fields.len() || after.fields.len() != tile.fields.len() {
                return Err(invalid("incomplete field patch"));
            }
            for field in &mut tile.fields {
                let Some((old, new)) = before
                    .fields
                    .iter()
                    .find(|f| f.id == field.id)
                    .zip(after.fields.iter().find(|f| f.id == field.id))
                else {
                    return Err(invalid("missing or duplicate field in tile patch"));
                };
                if old.enabled != new.enabled {
                    field.enabled = new.enabled;
                }
            }
        }
        // Merge independent moves. Two edits assigning different metrics to the same
        // position are ambiguous, so ask the user to reload instead of losing either edit.
        let mut order: Vec<_> = current.iter().map(|t| t.metric).collect();
        for ((before, after), slot) in self.base.iter().zip(&self.draft).zip(&mut order) {
            if before.metric == after.metric || *slot == after.metric {
                continue;
            }
            if *slot != before.metric {
                return Err(invalid(tr(
                    "另一個視窗已變更指標順序，請重新載入設定後再排序。",
                )));
            }
            *slot = after.metric;
        }
        current.sort_by_key(|tile| order.iter().position(|m| *m == tile.metric));
        Ok(())
    }
}

/// Merges `patch` into the document `disk` (or a fresh default one). Returns the document to
/// write and the settings it means. Only patched keys change; those are stored normalized, and a
/// tile or field keeps any extra keys it already had.
fn apply(disk: Option<&[u8]>, patch: &Patch) -> io::Result<(Map<String, Value>, Config)> {
    let mut doc = match disk {
        Some(raw) => match serde_json::from_slice::<Value>(raw)? {
            Value::Object(map) => map,
            _ => return Err(invalid("settings file is not a JSON object")),
        },
        None => match serde_json::to_value(Config::default())? {
            Value::Object(map) => map,
            _ => Map::new(),
        },
    };
    let old_tiles = patch
        .contains_key("tiles")
        .then(|| doc.get("tiles").cloned())
        .flatten();
    let known = known_keys();
    let touched: Vec<&String> = patch.keys().filter(|key| known.contains(key)).collect();
    let mut tile_patch = None;
    for key in &touched {
        if *key == "tiles" && patch[*key].is_object() {
            tile_patch = Some(TilePatch::deserialize(&patch[*key])?);
        } else {
            doc.insert((*key).clone(), patch[*key].clone());
        }
    }
    // Read the merged in-memory document directly, without a JSON encode/parse round trip.
    let entries = doc.iter().map(|(k, v)| (k.as_str(), v));
    let mut config =
        Config::deserialize(serde::de::value::MapDeserializer::new(entries))?.normalized();
    if doc.contains_key("target") && !doc.contains_key("auto_detect") {
        config.auto_detect = false; // As in `Config::parse`.
    }
    if let Some(edits) = tile_patch {
        edits.apply(&mut config.tiles)?;
    }
    if let Value::Object(normal) = serde_json::to_value(&config)? {
        for key in touched {
            let Some(value) = normal.get(key) else {
                continue;
            };
            let value = if key == "tiles" {
                merge_tiles(old_tiles.as_ref(), value)
            } else {
                value.clone()
            };
            doc.insert(key.clone(), value);
        }
    }
    Ok((doc, config))
}

/// Overlays `update` on `base`, keeping keys that only `base` has.
fn overlay(base: Option<&Value>, update: &Value) -> Map<String, Value> {
    let mut object = base.and_then(Value::as_object).cloned().unwrap_or_default();
    if let Some(update) = update.as_object() {
        object.extend(update.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    object
}

fn merge_tiles(old: Option<&Value>, new: &Value) -> Value {
    let Some(new) = new.as_array() else {
        return new.clone();
    };
    let old: &[Value] = old.and_then(Value::as_array).map_or(&[], Vec::as_slice);
    Value::Array(
        new.iter()
            .map(|tile| {
                let raw = old.iter().find(|t| t.get("metric") == tile.get("metric"));
                let mut merged = overlay(raw, tile);
                let raw_fields: &[Value] = raw
                    .and_then(|t| t.get("fields"))
                    .and_then(Value::as_array)
                    .map_or(&[], Vec::as_slice);
                if let Some(fields) = tile.get("fields").and_then(Value::as_array) {
                    let mut merged_fields: Vec<_> = fields
                        .iter()
                        .map(|field| {
                            let base = raw_fields.iter().find(|f| f.get("id") == field.get("id"));
                            Value::Object(overlay(base, field))
                        })
                        .collect();
                    // This version may not know all fields in a newer settings file.
                    merged_fields.extend(
                        raw_fields
                            .iter()
                            .filter(|raw| !fields.iter().any(|f| f.get("id") == raw.get("id")))
                            .cloned(),
                    );
                    merged.insert("fields".into(), Value::Array(merged_fields));
                }
                Value::Object(merged)
            })
            .collect(),
    )
}

/// Writes to a sibling file, flushes it, then renames it over the target, so a reader or a crash
/// sees the old file or the whole new one.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let temp = path.with_extension(format!(
        "{}.{}.tmp",
        std::process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    // Only clean up after exclusive creation succeeds. A colliding path belongs to someone else.
    let mut file = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
        return result;
    }
    // Best effort: the rename is already visible; this only makes it survive a power cut.
    if let Some(dir) = path.parent() {
        let _ = File::open(dir).and_then(|d| d.sync_all());
    }
    Ok(())
}

fn lock_settings(path: &Path) -> io::Result<File> {
    let dir = path
        .parent()
        .ok_or_else(|| invalid("configuration parent"))?;
    fs::create_dir_all(dir)?;
    // The lock file stays; it is the rendezvous point between editors. Dropping the handle unlocks.
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(path.with_file_name("settings.json.lock"))?;
    lock.lock()?;
    Ok(lock)
}

fn update_at(path: &Path, patch: &Patch, migrate: bool) -> io::Result<Config> {
    let _lock = lock_settings(path)?;
    let raw = match read_document(path)? {
        None if migrate => read_document(&legacy_config_path())?,
        raw => raw,
    };
    let (doc, config) = apply(raw.as_deref(), patch)?;
    let bytes = serde_json::to_vec_pretty(&doc)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(invalid("settings exceed 4 MiB"));
    }
    write_atomic(path, &bytes)?;
    Ok(config)
}

/// A set of top-level settings to change. Absent keys stay exactly as they are on disk, so a full
/// snapshot (the original `--control` format) is simply a patch that touches everything.
pub type Patch = Map<String, Value>;

impl Config {
    pub fn load() -> io::Result<Self> {
        let path = config_path();
        if let Some(raw) = read_document(&path)? {
            return Self::parse(&raw);
        }
        let Some(legacy) = read_document(&legacy_config_path())? else {
            return Ok(Self::default());
        };
        // A concurrent editor may have saved in the meantime. Migrate only if still absent.
        let _lock = lock_settings(&path)?;
        if let Some(raw) = read_document(&path)? {
            return Self::parse(&raw);
        }
        let config = Self::parse(&legacy)?;
        write_atomic(&path, &legacy)?;
        Ok(config)
    }

    /// The settings that differ in `next`, as a patch.
    pub fn changes(&self, next: &Self) -> Patch {
        let (Ok(Value::Object(old)), Ok(Value::Object(new))) =
            (serde_json::to_value(self), serde_json::to_value(next))
        else {
            return Patch::new();
        };
        let mut patch: Patch = new
            .into_iter()
            .filter(|(key, value)| old.get(key) != Some(value))
            .collect();
        if let Some(tiles) = patch.get_mut("tiles") {
            *tiles = serde_json::json!({ "base": old["tiles"], "draft": tiles.take() });
        }
        patch
    }

    /// The settings as they would be with `patch` applied to the file right now. Nothing is written.
    pub fn preview(patch: &Patch) -> io::Result<Self> {
        let raw = match read_document(&config_path())? {
            Some(raw) => Some(raw),
            None => read_document(&legacy_config_path())?,
        };
        apply(raw.as_deref(), patch).map(|(_, config)| config)
    }

    /// Applies `patch` to the file as it is now and saves the result. Read, merge and write happen
    /// under one lock, so editors running at the same time never overwrite each other's fields;
    /// settings outside the patch, including ones this version does not know, are left alone.
    pub fn update(patch: &Patch) -> io::Result<Self> {
        update_at(&config_path(), patch, true)
    }

    pub fn parse(raw: &[u8]) -> io::Result<Self> {
        #[derive(Deserialize)]
        struct Keys {
            target: Option<serde::de::IgnoredAny>,
            auto_detect: Option<serde::de::IgnoredAny>,
        }
        let mut config = serde_json::from_slice::<Self>(raw)?;
        let keys: Keys = serde_json::from_slice(raw)?;
        // Files from before automatic detection name the one game they track; keep doing that.
        if keys.target.is_some() && keys.auto_detect.is_none() {
            config.auto_detect = false;
        }
        Ok(config.normalized())
    }

    pub(crate) fn normalized(self) -> Self {
        let mut config = self;
        let mut seen = std::collections::HashSet::new();
        config.tiles.retain(|tile| seen.insert(tile.metric));
        let insert_at = config
            .tiles
            .iter()
            .position(|t| t.metric == Metric::FrameTime)
            .unwrap_or(config.tiles.len());
        let added = Metric::ALL
            .into_iter()
            .filter(|m| !seen.contains(m))
            .map(|metric| Tile::default_for(metric, true));
        config.tiles.splice(insert_at..insert_at, added);
        for tile in &mut config.tiles {
            tile.normalize_fields();
        }
        config.columns = config.columns.clamp(1, 3);
        config.corner = config.corner.min(3);
        config.width = config.width.clamp(180, 1000);
        config.x = config.x.clamp(0, 500);
        config.y = config.y.clamp(0, 500);
        if config.timing_log_limit_mb > 0 {
            config.timing_log_limit_mb = config
                .timing_log_limit_mb
                .clamp(LOG_LIMIT_MIN, LOG_LIMIT_MAX);
        }
        config
    }

    /// The GPU to monitor, or `None` for automatic.
    pub fn gpu_selection(&self) -> Option<&str> {
        Some(self.gpu.trim()).filter(|id| !id.is_empty())
    }

    pub fn wants(&self, metric: Metric) -> bool {
        self.tiles
            .iter()
            .any(|tile| tile.metric == metric && tile.enabled)
    }

    pub fn wants_field(&self, metric: Metric, id: &str) -> bool {
        self.tiles
            .iter()
            .find(|tile| tile.metric == metric)
            .is_some_and(|tile| tile.wants_field(id))
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::{Config, Metric, Style};
    use std::cell::Cell;

    thread_local! {
        pub static DISCOVERIES: Cell<usize> = const { Cell::new(0) };
    }

    #[test]
    fn parse_scans_steam_libraries_only_for_a_missing_timing_path() {
        let before = DISCOVERIES.with(Cell::get);
        let cfg = Config::parse(br#"{"timing_path":"/tmp/t","width":300}"#).unwrap();
        assert_eq!(DISCOVERIES.with(Cell::get), before);
        assert_eq!(cfg.timing_path, "/tmp/t");
        assert_eq!(cfg.width, 300);
        assert_eq!(cfg.target, "Client-Win64-Shipping.exe");
        assert!(cfg.hover_hide);

        let parsed = Config::parse(b"{}").unwrap();
        assert_eq!(DISCOVERIES.with(Cell::get), before + 1);
        let default = Config::default();
        assert_eq!(
            serde_json::to_value(&parsed).unwrap(),
            serde_json::to_value(&default).unwrap(),
            "an empty document still means the defaults"
        );

        let before = DISCOVERIES.with(Cell::get);
        let explicit = Config::parse(br#"{"timing_path":""}"#).unwrap();
        assert_eq!(DISCOVERIES.with(Cell::get), before);
        assert_eq!(explicit.timing_path, "");

        assert!(Config::parse(br#"{"width":1,"width":2}"#).is_err());
    }

    #[test]
    fn detection_is_on_unless_an_older_file_names_its_game() {
        let auto = |json: &str| Config::parse(json.as_bytes()).unwrap().auto_detect;
        assert!(Config::base().auto_detect);
        assert!(auto(r#"{"timing_path":""}"#));
        assert!(!auto(r#"{"timing_path":"","target":"game.exe"}"#));
        assert!(!auto(r#"{"timing_path":"","auto_detect":false}"#));
        assert!(auto(
            r#"{"timing_path":"","target":"game.exe","auto_detect":true}"#
        ));
        // Applying an unrelated change must not turn it on either.
        let patch = json!({"width": 300}).as_object().unwrap().clone();
        let old = br#"{"timing_path":"","target":"game.exe"}"#;
        assert!(!apply(Some(old), &patch).unwrap().1.auto_detect);
    }

    #[test]
    fn styles_are_saved_by_name_and_unknown_ones_fall_back() {
        for (style, _) in Style::ALL {
            let json = json!({"timing_path": "", "style": style.class()}).to_string();
            let config = Config::parse(json.as_bytes()).unwrap();
            assert_eq!(config.style, style);
            assert_eq!(
                serde_json::to_value(config.style).unwrap(),
                json!(style.class())
            );
        }
        let style = |json: &str| Config::parse(json.as_bytes()).unwrap().style;
        assert_eq!(style(r#"{"timing_path":""}"#), Style::Standard);
        assert_eq!(
            style(r#"{"timing_path":"","style":"hologram"}"#),
            Style::Standard
        );
    }

    use super::{Patch, apply, update_at};
    use serde_json::{Value, json};
    use std::{fs, path::PathBuf};

    /// A private directory with a settings file; nothing touches the real configuration.
    struct Fixture(PathBuf);

    impl Fixture {
        fn new(name: &str, document: Option<&str>) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "vitals-monitor-config-{name}-{}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            let fixture = Self(dir.join("settings.json"));
            if let Some(document) = document {
                fs::write(&fixture.0, document).unwrap();
            }
            fixture
        }

        fn update(&self, patch: Value) -> std::io::Result<Config> {
            let Value::Object(patch) = patch else {
                panic!("patch must be an object");
            };
            update_at(&self.0, &patch, false)
        }

        fn disk(&self) -> Value {
            serde_json::from_slice(&fs::read(&self.0).unwrap()).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(self.0.parent().unwrap());
        }
    }

    const RICH: &str = r#"{
        "timing_path": "/t", "width": 300, "css": ".hud { color: red; }",
        "auto_detect": true,
        "blacklist": [{"name": "launcher.exe", "enabled": true}],
        "profiles": {"Game.exe": {"columns": 2}},
        "recording": {"enabled": true},
        "tiles": [{"metric": "gpu", "enabled": true, "pin": 3,
                   "fields": [{"id": "util", "enabled": true, "label": "x"}]}]
    }"#;

    #[test]
    fn editor_patch_keeps_fields_it_does_not_edit() {
        let fx = Fixture::new("keeps", Some(RICH));
        // What the settings app sends: only the settings it changed.
        let before = Config::parse(RICH.as_bytes()).unwrap();
        let mut draft = before.clone();
        draft.width = 500;
        let patch = before.changes(&draft);
        assert_eq!(patch.keys().collect::<Vec<_>>(), ["width"]);
        fx.update(Value::Object(patch)).unwrap();
        let disk = fx.disk();
        assert_eq!(disk["width"], 500);
        assert_eq!(disk["auto_detect"], true);
        assert_eq!(disk["blacklist"][0]["name"], "launcher.exe");
        assert_eq!(disk["profiles"]["Game.exe"]["columns"], 2);
        assert_eq!(disk["recording"]["enabled"], true);
        assert_eq!(disk["css"], ".hud { color: red; }");
    }

    #[test]
    fn touched_tiles_keep_unknown_tile_and_field_keys() {
        let fx = Fixture::new("tiles", Some(RICH));
        let mut tiles = Config::parse(RICH.as_bytes()).unwrap().tiles;
        tiles[0].fields[0].enabled = false;
        fx.update(json!({ "tiles": tiles })).unwrap();
        let gpu = &fx.disk()["tiles"][0];
        assert_eq!(gpu["pin"], 3);
        assert_eq!(gpu["fields"][0]["label"], "x");
        assert_eq!(gpu["fields"][0]["enabled"], false);
    }

    #[test]
    fn a_stale_editor_does_not_overwrite_what_another_changed() {
        let fx = Fixture::new("stale", Some(RICH));
        // GTK opened here; DMS then changes the stylesheet and the blacklist...
        let opened = Config::parse(RICH.as_bytes()).unwrap();
        fx.update(json!({
            "css": ".hud { color: blue; }",
            "blacklist": [{"name": "other.exe", "enabled": false}]
        }))
        .unwrap();
        // ...and GTK, whose copy of both is now stale, saves its own change.
        let mut draft = opened.clone();
        draft.columns = 2;
        let saved = fx.update(json!(opened.changes(&draft))).unwrap();
        let disk = fx.disk();
        assert_eq!(disk["columns"], 2);
        assert_eq!(disk["css"], ".hud { color: blue; }");
        assert_eq!(disk["blacklist"][0]["name"], "other.exe");
        assert_eq!(
            saved.css, ".hud { color: blue; }",
            "result reflects the disk"
        );
        assert!(!saved.blacklist[0].enabled);
    }

    #[test]
    fn full_snapshot_from_an_old_client_still_applies() {
        let fx = Fixture::new("legacy", Some(RICH));
        let mut snapshot = Config::parse(RICH.as_bytes()).unwrap();
        snapshot.target = "Old.exe".into();
        snapshot.auto_detect = false;
        snapshot.blacklist.clear();
        fx.update(serde_json::to_value(&snapshot).unwrap()).unwrap();
        let disk = fx.disk();
        assert_eq!(disk["target"], "Old.exe");
        assert_eq!(disk["auto_detect"], false, "a client that sends it owns it");
        assert_eq!(disk["blacklist"], json!([]));
        assert_eq!(disk["profiles"]["Game.exe"]["columns"], 2, "unknown stays");
    }

    #[test]
    fn preview_merges_without_writing() {
        let fx = Fixture::new("preview", Some(RICH));
        let Value::Object(patch) = json!({"width": 640}) else {
            unreachable!()
        };
        let before = fs::read(&fx.0).unwrap();
        let (_, config) = apply(Some(&before), &patch).unwrap();
        assert_eq!(config.width, 640);
        assert!(config.auto_detect && config.blacklist.len() == 1);
        assert_eq!(fs::read(&fx.0).unwrap(), before);
    }

    #[test]
    fn unreadable_or_invalid_input_never_clobbers_the_file() {
        let fx = Fixture::new("corrupt", Some("{ not json"));
        assert!(fx.update(json!({"width": 400})).is_err());
        assert_eq!(fs::read_to_string(&fx.0).unwrap(), "{ not json");

        let fx = Fixture::new("badtype", Some(RICH));
        let before = fs::read(&fx.0).unwrap();
        assert!(fx.update(json!({"width": "wide"})).is_err());
        assert_eq!(fs::read(&fx.0).unwrap(), before);
        let leftovers = fs::read_dir(fx.0.parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn unknown_patch_keys_are_ignored_and_a_missing_file_is_created_whole() {
        let fx = Fixture::new("fresh", None);
        let saved = fx.update(json!({"width": 321, "bogus": 1})).unwrap();
        assert_eq!(saved.width, 321);
        let disk = fx.disk();
        assert!(disk.get("bogus").is_none());
        assert_eq!(disk["width"], 321);
        assert_eq!(disk["tiles"].as_array().unwrap().len(), Metric::ALL.len());
        assert!(disk.get("blacklist").is_some());
    }

    #[test]
    fn simultaneous_editors_all_land() {
        let fx = Fixture::new("race", Some(RICH));
        let path = std::sync::Arc::new(fx.0.clone());
        let workers: Vec<_> = (0..8)
            .map(|n| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for round in 0..20 {
                        let key = ["x", "y", "width", "columns"][n % 4];
                        let mut patch = Patch::new();
                        // Each key has two writers; the last value either writes is its own.
                        patch.insert(key.into(), json!(200 + n + round % 2));
                        patch.insert("css".into(), json!(format!("/* {n} {round} */")));
                        update_at(&path, &patch, false).unwrap();
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        let disk = fx.disk();
        // The file always parses and the fields nobody patched are intact.
        assert_eq!(disk["auto_detect"], true);
        assert_eq!(disk["blacklist"][0]["name"], "launcher.exe");
        assert_eq!(disk["profiles"]["Game.exe"]["columns"], 2);
        for key in ["x", "y", "width"] {
            assert!(disk[key].as_i64().unwrap() >= 200, "{key}");
        }
    }

    #[test]
    fn gpu_defaults_to_automatic_and_round_trips() {
        let config = Config::parse(br#"{"timing_path":""}"#).unwrap();
        assert_eq!(config.gpu, "");
        assert_eq!(config.gpu_selection(), None);
        let fx = Fixture::new("gpu", Some(RICH));
        let saved = fx.update(json!({"gpu": " pci:0000:01:00.0 "})).unwrap();
        assert_eq!(saved.gpu_selection(), Some("pci:0000:01:00.0"));
        assert_eq!(fx.disk()["width"], 300, "other settings stay");
    }

    #[test]
    fn changes_lists_only_differences() {
        let a = Config::parse(b"{\"timing_path\":\"\"}").unwrap();
        let mut b = a.clone();
        assert!(a.changes(&b).is_empty());
        b.css = "x".into();
        b.tiles[2].enabled = false;
        let mut keys: Vec<_> = a.changes(&b).keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["css", "tiles"]);
    }

    #[test]
    fn the_log_limit_is_off_unless_set_and_then_bounded() {
        let limit = |json: &str| Config::parse(json.as_bytes()).unwrap().timing_log_limit_mb;
        assert_eq!(limit(r#"{"timing_path":""}"#), 0);
        assert_eq!(limit(r#"{"timing_path":"","timing_log_limit_mb":0}"#), 0);
        assert_eq!(limit(r#"{"timing_path":"","timing_log_limit_mb":3}"#), 10);
        assert_eq!(
            limit(r#"{"timing_path":"","timing_log_limit_mb":250}"#),
            250
        );
    }

    #[test]
    fn normalizes_fields_on_legacy_config() {
        let legacy = br#"{"tiles":[{"metric":"gpu","enabled":false}]}"#;
        let cfg = Config::parse(legacy).unwrap();
        assert!(!cfg.wants(Metric::Gpu));
        assert!(!cfg.wants_field(Metric::Gpu, "util"));
        assert!(cfg.wants(Metric::Cpu));
        assert!(cfg.wants_field(Metric::Cpu, "temp"));
        let gpu = cfg.tiles.iter().find(|t| t.metric == Metric::Gpu).unwrap();
        assert_eq!(gpu.fields.len(), 5);
        assert!(gpu.fields.iter().all(|f| f.enabled));
    }

    #[test]
    fn stale_editors_can_toggle_different_tiles() {
        let fx = Fixture::new("both", Some(RICH));
        let base = Config::parse(RICH.as_bytes()).unwrap();
        let mut a = base.clone();
        let mut b = base.clone();
        a.tiles[0].enabled = false;
        b.tiles[1].enabled = false;
        fx.update(Value::Object(base.changes(&a))).unwrap();
        let out = fx.update(Value::Object(base.changes(&b))).unwrap();
        assert!(!out.tiles[0].enabled && !out.tiles[1].enabled);
    }

    #[test]
    fn tile_edits_follow_ids_across_reorders_and_keep_extra_fields() {
        let mut raw: Value = serde_json::from_str(RICH).unwrap();
        let extra = json!({"id":"future", "enabled":false, "key":123});
        raw["tiles"][0]["fields"]
            .as_array_mut()
            .unwrap()
            .push(extra.clone());
        let fx = Fixture::new("fields", Some(&raw.to_string()));
        let base = Config::parse(&fs::read(&fx.0).unwrap()).unwrap();
        let mut first = base.clone();
        first.tiles[0].fields[0].enabled = false;
        first.tiles.swap(0, 1);
        fx.update(Value::Object(base.changes(&first))).unwrap();

        let mut other = base.clone();
        other.tiles[0].fields[1].enabled = false;
        other.tiles[0].fields.reverse();
        // DMS builds this object from the original and edited arrays.
        let patch = json!({"tiles": {"base": base.tiles, "draft": other.tiles}});
        let before = fs::read(&fx.0).unwrap();
        let (_, preview) = apply(Some(&before), patch.as_object().unwrap()).unwrap();
        assert_eq!(fs::read(&fx.0).unwrap(), before);
        let saved = fx.update(patch).unwrap();
        assert!(preview.tiles == saved.tiles);
        assert_eq!(saved.tiles[1].metric, Metric::Gpu);
        assert!(!saved.wants_field(Metric::Gpu, "util"));
        assert!(!saved.wants_field(Metric::Gpu, "temp"));
        let gpu = &fx.disk()["tiles"][1];
        assert_eq!(gpu["pin"], 3);
        assert_eq!(gpu["fields"][0]["label"], "x");
        assert_eq!(gpu["fields"].as_array().unwrap().last(), Some(&extra));
    }

    #[test]
    fn disjoint_reorders_merge_and_conflicting_reorders_leave_the_file_alone() {
        let fx = Fixture::new("reorder", Some(RICH));
        let base = Config::parse(RICH.as_bytes()).unwrap();
        let reorder = |a, b| {
            let mut draft = base.clone();
            draft.tiles.swap(a, b);
            fx.update(Value::Object(base.changes(&draft)))
        };
        reorder(0, 1).unwrap();
        let merged = reorder(2, 3).unwrap();
        assert_eq!(merged.tiles[0].metric, base.tiles[1].metric);
        assert_eq!(merged.tiles[3].metric, base.tiles[2].metric);
        assert!(reorder(0, 1).unwrap().tiles == merged.tiles, "idempotent");
        let before = fs::read(&fx.0).unwrap();
        assert!(reorder(1, 2).is_err());
        assert_eq!(fs::read(&fx.0).unwrap(), before);
    }

    #[test]
    fn invalid_tile_patch_does_not_partially_apply() {
        let fx = Fixture::new("partial", Some(RICH));
        let base = Config::parse(RICH.as_bytes()).unwrap();
        let mut draft = base.clone();
        draft.columns = 2;
        draft.tiles[0].fields.pop();
        assert!(fx.update(Value::Object(base.changes(&draft))).is_err());
        draft.tiles[0] = draft.tiles[1].clone();
        assert!(fx.update(Value::Object(base.changes(&draft))).is_err());
        assert_eq!(fs::read_to_string(&fx.0).unwrap(), RICH);
    }

    #[test]
    fn settings_limit_applies_to_encoded_output_and_input() {
        let fx = Fixture::new("limits", Some(RICH));
        let limit = super::MAX_FILE_BYTES as usize;
        // JSON escaping can take a smaller patch over the limit.
        assert!(fx.update(json!({"css": "\n".repeat(limit/2)})).is_err());
        assert_eq!(fs::read_to_string(&fx.0).unwrap(), RICH);
        let mut raw = RICH.to_owned();
        raw.push_str(&" ".repeat(limit - raw.len()));
        fs::write(&fx.0, &raw).unwrap();
        assert_eq!(super::read_document(&fx.0).unwrap().unwrap().len(), limit);
        raw.push(' ');
        fs::write(&fx.0, &raw).unwrap();
        assert!(fx.update(json!({"width": 500})).is_err());
        assert_eq!(fs::read_to_string(&fx.0).unwrap(), raw);
    }

    #[test]
    fn settings_and_lock_created_private() {
        use std::os::unix::fs::PermissionsExt;
        let fx = Fixture::new("permissions", None);
        fx.update(json!({"timing_path": ""})).unwrap();
        for path in [&fx.0, &fx.0.with_extension("json.lock")] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}
