use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{
    collections::HashMap,
    env,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};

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

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BlacklistEntry {
    pub name: String,
    pub enabled: bool,
}

#[derive(Clone, Serialize, Deserialize)]
// Missing fields come from `base`, which skips the Steam library scan; `parse` only runs that scan
// when the timing path is actually absent, so an apply or preview never touches library disks.
#[serde(default = "Config::base")]
pub struct Config {
    pub tiles: Vec<Tile>,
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
    pub gnumon: String,
    #[serde(default)]
    pub blacklist: Vec<BlacklistEntry>,
    /// `GpuChoice::id` of the GPU to monitor; empty means automatic.
    pub gpu: String,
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
            columns: 1,
            width: 440,
            x: 16,
            y: 8,
            corner: 0,
            hover_hide: true,
            overlay: false,
            auto_show: true,
            auto_detect: false,
            css: String::new(),
            target: "Client-Win64-Shipping.exe".into(),
            timing_path: String::new(),
            gnumon: env::var("HOME")
                .map(|home| format!("{home}/gnumon/build/gnumon-cli"))
                .unwrap_or_default(),
            blacklist: Vec::new(),
            gpu: String::new(),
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

fn read_document(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(raw) => Ok(Some(raw)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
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
    let old_tiles = doc.get("tiles").cloned();
    let known = known_keys();
    let touched: Vec<&String> = patch.keys().filter(|key| known.contains(key)).collect();
    for key in &touched {
        doc.insert((*key).clone(), patch[*key].clone());
    }
    let config = Config::parse(&serde_json::to_vec(&doc)?)?;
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
                    let fields = fields
                        .iter()
                        .map(|field| {
                            let base = raw_fields.iter().find(|f| f.get("id") == field.get("id"));
                            Value::Object(overlay(base, field))
                        })
                        .collect();
                    merged.insert("fields".into(), Value::Array(fields));
                }
                Value::Object(merged)
            })
            .collect(),
    )
}

/// Writes to a sibling file, flushes it, then renames it over the target, so a reader or a crash
/// sees the old file or the whole new one.
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    let result = (|| {
        let mut file = File::create(&temp)?;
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
    write_atomic(path, &serde_json::to_vec_pretty(&doc)?)?;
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
        new.into_iter()
            .filter(|(key, value)| old.get(key) != Some(value))
            .collect()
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
        let mut config: Self = serde_json::from_slice(raw)?;
        let mut seen = std::collections::HashSet::new();
        config.tiles.retain(|tile| seen.insert(tile.metric));
        let frame_time_pos = config
            .tiles
            .iter()
            .position(|t| t.metric == Metric::FrameTime);
        let mut added = Metric::ALL
            .into_iter()
            .filter(|m| !seen.contains(m))
            .map(|metric| Tile::default_for(metric, true))
            .collect::<Vec<_>>();
        if let Some(pos) = frame_time_pos {
            for tile in added.drain(..) {
                let insert_at = config
                    .tiles
                    .iter()
                    .position(|t| t.metric == Metric::FrameTime)
                    .unwrap_or(pos);
                config.tiles.insert(insert_at, tile);
            }
        } else {
            config.tiles.extend(added);
        }
        for tile in &mut config.tiles {
            tile.normalize_fields();
        }
        config.columns = config.columns.clamp(1, 3);
        config.corner = config.corner.min(3);
        config.width = config.width.clamp(180, 1000);
        config.x = config.x.clamp(0, 500);
        config.y = config.y.clamp(0, 500);
        Ok(config)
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
    use super::{Config, Metric};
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
        // What the GTK editor sends: only the settings it changed.
        let before = Config::parse(RICH.as_bytes()).unwrap();
        let mut draft = before.clone();
        draft.width = 500;
        draft.auto_detect = false;
        draft.blacklist.clear();
        let mut patch = before.changes(&draft);
        // GTK never edits these two, so it never lists them.
        patch.remove("auto_detect");
        patch.remove("blacklist");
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
}
