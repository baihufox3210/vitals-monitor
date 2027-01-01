//! Standalone per-game profiles.
//!
//! A profile stores the HUD layout slice of [`Config`] (tiles, style, position, width, columns, hover,
//! NGX/GNUMON paths) plus the keys used to match it to a running game. Process detection
//! (`target`, `auto_detect`, `blacklist`), global enable flags (`overlay`, `auto_show`) and `css`
//! are never stored or overridden.
//!
//! Storage is `$XDG_CONFIG_HOME/vitals-monitor/profiles.json` (fallback `~/.config`), separate
//! from `settings.json`. Every mutation takes an in-process mutex *and* an exclusive `flock` on
//! `profiles.json.lock`, re-reads the file under the lock, applies the change and replaces the
//! file atomically (unique temp file, fsync, rename). Concurrent interfaces (settings UI, DMS
//! handler, other processes) therefore serialize and never lose each other's updates.
//!
//! Matching: a nonzero Steam App ID match wins over an executable basename match
//! (case-insensitive). Both keys are unique across the store, so matching is deterministic.

use crate::config::{self, Config, MAX_FILE_BYTES, Style, Tile};
use serde::{Deserialize, Serialize};
use std::{
    env,
    ffi::OsString,
    fmt::{self, Debug},
    fs::{self, File, OpenOptions},
    io,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::Mutex,
};

pub const FORMAT_VERSION: u32 = 1;
pub const MAX_PROFILES: usize = 256;
const MAX_NAME_CHARS: usize = 64;
const MAX_EXE_CHARS: usize = 255;
const MAX_PATH_CHARS: usize = 4096;
const MAX_TILES: usize = 64;

#[derive(Debug)]
pub enum ProfileError {
    /// Bad name, key or settings; the message is user-presentable.
    Invalid(String),
    /// Another profile already owns the Steam App ID or executable.
    Conflict(String),
    /// The store file exists but can't be used; it is never overwritten in this state.
    Corrupt(String),
    Io(io::Error),
}

impl fmt::Display for ProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(m) => write!(f, "invalid profile: {m}"),
            Self::Conflict(m) => write!(f, "profile conflict: {m}"),
            Self::Corrupt(m) => write!(f, "profile store unusable: {m}"),
            Self::Io(e) => write!(f, "profile store I/O error: {e}"),
        }
    }
}

impl std::error::Error for ProfileError {}

impl From<io::Error> for ProfileError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, ProfileError>;

/// The slice of [`Config`] a profile overrides.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileSettings {
    pub tiles: Vec<Tile>,
    /// Absent in profiles saved before there were styles; those follow the global one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<Style>,
    pub columns: u32,
    pub width: i32,
    pub x: i32,
    pub y: i32,
    pub corner: u32,
    pub hover_hide: bool,
    /// NGX frame timing file. May be empty (explicit "none").
    pub timing_path: String,
    pub gnumon: String,
}

impl ProfileSettings {
    pub fn from_config(config: &Config) -> Self {
        Self {
            tiles: config.tiles.clone(),
            style: Some(config.style),
            columns: config.columns,
            width: config.width,
            x: config.x,
            y: config.y,
            corner: config.corner,
            hover_hide: config.hover_hide,
            timing_path: config.timing_path.clone(),
            gnumon: config.gnumon.clone(),
        }
    }

    fn validate(&self) -> Result<()> {
        if self.tiles.len() > MAX_TILES {
            return Err(ProfileError::Invalid("too many tiles".into()));
        }
        for p in [&self.timing_path, &self.gnumon] {
            if p.chars().count() > MAX_PATH_CHARS || p.contains('\0') {
                return Err(ProfileError::Invalid(
                    "path too long or contains NUL".into(),
                ));
            }
        }
        Ok(())
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    /// Unique (case-insensitive) display name, 1..=64 chars.
    pub name: String,
    /// Steam App ID; 0 means "not matched by App ID".
    #[serde(default)]
    pub steam_app_id: u32,
    /// Executable basename; empty means "not matched by executable".
    #[serde(default)]
    pub executable: String,
    pub settings: ProfileSettings,
}

impl Debug for Profile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Profile")
            .field("name", &self.name)
            .field("steam_app_id", &self.steam_app_id)
            .field("executable", &self.executable)
            .finish_non_exhaustive()
    }
}

impl Profile {
    /// Snapshot the current Config UI configuration under `name`. `executable` may be a path
    /// (Unix or Windows); only its basename is kept. At least one match key is required.
    pub fn from_config(
        name: &str,
        steam_app_id: u32,
        executable: &str,
        config: &Config,
    ) -> Result<Self> {
        Self {
            name: name.into(),
            steam_app_id,
            executable: executable.into(),
            settings: ProfileSettings::from_config(config),
        }
        .normalized()
    }

    /// Trim/normalize the name and executable and validate everything.
    pub fn normalized(mut self) -> Result<Self> {
        self.name = self.name.trim().to_owned();
        let n = self.name.chars().count();
        if n == 0 || n > MAX_NAME_CHARS || self.name.chars().any(char::is_control) {
            return Err(ProfileError::Invalid(format!(
                "name must be 1-{MAX_NAME_CHARS} printable characters"
            )));
        }
        self.executable = normalize_executable(&self.executable)?;
        if self.steam_app_id == 0 && self.executable.is_empty() {
            return Err(ProfileError::Invalid(
                "a Steam App ID or an executable name is required".into(),
            ));
        }
        self.settings.validate()?;
        Ok(self)
    }

    /// Clone `base` with this profile's settings applied and re-normalized/clamped exactly like
    /// a loaded settings file. Non-profile fields (process detection, enable flags, css) are
    /// copied from `base` untouched.
    pub fn apply_to(&self, base: &Config) -> Config {
        let mut c = base.clone();
        let s = &self.settings;
        c.tiles = s.tiles.clone();
        c.style = s.style.unwrap_or(base.style);
        c.columns = s.columns;
        c.width = s.width;
        c.x = s.x;
        c.y = s.y;
        c.corner = s.corner;
        c.hover_hide = s.hover_hide;
        c.timing_path = s.timing_path.clone();
        c.gnumon = s.gnumon.clone();
        c.normalized()
    }
}

fn normalize_executable(raw: &str) -> Result<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(String::new());
    }
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("").trim();
    if base.is_empty() || base.chars().count() > MAX_EXE_CHARS || base.chars().any(char::is_control)
    {
        return Err(ProfileError::Invalid("bad executable name".into()));
    }
    Ok(base.to_owned())
}

fn fold(s: &str) -> String {
    s.to_lowercase()
}

/// Deterministic match over a profile slice: nonzero App ID first, then executable basename.
pub fn match_profile<'a>(
    profiles: &'a [Profile],
    steam_app_id: u32,
    executable: &str,
) -> Option<&'a Profile> {
    if steam_app_id != 0
        && let Some(p) = profiles
            .iter()
            .filter(|p| p.steam_app_id == steam_app_id)
            .min_by_key(|p| fold(&p.name))
    {
        return Some(p);
    }
    let exe = normalize_executable(executable)
        .ok()
        .filter(|e| !e.is_empty())?;
    let exe = fold(&exe);
    profiles
        .iter()
        .filter(|p| !p.executable.is_empty() && fold(&p.executable) == exe)
        .min_by_key(|p| fold(&p.name))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpsertOutcome {
    Created,
    Updated,
    Unchanged,
}

#[derive(Serialize, Deserialize)]
struct StoreFile {
    #[serde(default = "one")]
    version: u32,
    #[serde(default)]
    profiles: Vec<Profile>,
}

fn one() -> u32 {
    1
}

pub fn default_path() -> PathBuf {
    path_from(env::var_os("XDG_CONFIG_HOME"), env::var_os("HOME"))
}

fn path_from(xdg: Option<OsString>, home: Option<OsString>) -> PathBuf {
    xdg.filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(home.unwrap_or_default()).join(".config"))
        .join("vitals-monitor/profiles.json")
}

/// Thread- and process-safe profile store. Share across threads with `Arc<ProfileStore>`; all
/// methods take `&self`. Reads (`list`, `get`, `find_match`, `apply_match`) use an in-memory
/// cache refreshed by `reload()` and by every mutation of this instance; call `reload()` to
/// observe changes made by other processes/instances. Cache refreshes and mutations of one
/// instance are serialized by the same mutex, so a stale read never replaces newer state.
pub struct ProfileStore {
    path: PathBuf,
    cache: Mutex<Cache>,
}

#[derive(Default)]
struct Cache {
    list: Vec<Profile>,
    /// Identity of the file `list` was read from (`None` = file absent).
    stamp: Option<Stamp>,
}

/// Cheap file identity: atomic replacement changes the inode, in-place edits change
/// mtime/length.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    mtime: (i64, i64),
    len: u64,
}

fn file_stamp(path: &Path) -> Result<Option<Stamp>> {
    match fs::metadata(path) {
        Ok(m) => Ok(Some(Stamp {
            dev: m.dev(),
            ino: m.ino(),
            mtime: (m.mtime(), m.mtime_nsec()),
            len: m.len(),
        })),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

impl ProfileStore {
    /// Open the store at the default XDG path and load it.
    pub fn open_default() -> Result<Self> {
        Self::open(default_path())
    }

    /// Open the store at `path` (missing file = empty store; nothing is created until a write).
    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        let store = Self {
            path: path.into(),
            cache: Mutex::new(Cache::default()),
        };
        store.reload()?;
        Ok(store)
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Refresh the cache if the file changed since it was last read; returns whether it was
    /// re-read. An unchanged file costs one `stat` (no read, parse or clone) and a missing file
    /// is never created. On error the previous cache is kept.
    pub fn reload(&self) -> Result<bool> {
        let mut cache = self.cache();
        // Stat before reading: a replace racing in between only causes one extra re-read.
        let stamp = file_stamp(&self.path)?;
        if stamp == cache.stamp {
            return Ok(false);
        }
        cache.list = read_store(&self.path)?;
        cache.stamp = stamp;
        Ok(true)
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// All profiles sorted by case-folded name.
    pub fn list(&self) -> Vec<Profile> {
        self.cache().list.clone()
    }

    pub fn get(&self, name: &str) -> Option<Profile> {
        let key = fold(name.trim());
        self.cache()
            .list
            .iter()
            .find(|p| fold(&p.name) == key)
            .cloned()
    }

    pub fn find_match(&self, steam_app_id: u32, executable: &str) -> Option<Profile> {
        match_profile(&self.cache().list, steam_app_id, executable).cloned()
    }

    /// Create or update (by case-insensitive name) a profile from the current Config.
    pub fn upsert_from_config(
        &self,
        name: &str,
        steam_app_id: u32,
        executable: &str,
        config: &Config,
    ) -> Result<UpsertOutcome> {
        self.upsert(Profile::from_config(
            name,
            steam_app_id,
            executable,
            config,
        )?)
    }

    /// Create or replace a profile by case-insensitive name. Fails with `Conflict` if another
    /// profile owns the same Steam App ID or executable.
    pub fn upsert(&self, profile: Profile) -> Result<UpsertOutcome> {
        let profile = profile.normalized()?;
        self.mutate(|list| {
            check_conflicts(list, &profile, Some(&profile.name))?;
            let key = fold(&profile.name);
            let outcome = match list.iter_mut().find(|p| fold(&p.name) == key) {
                Some(existing) if *existing == profile => UpsertOutcome::Unchanged,
                Some(existing) => {
                    *existing = profile;
                    UpsertOutcome::Updated
                }
                None => {
                    if list.len() >= MAX_PROFILES {
                        return Err(ProfileError::Invalid(format!(
                            "at most {MAX_PROFILES} profiles"
                        )));
                    }
                    list.push(profile);
                    UpsertOutcome::Created
                }
            };
            Ok((outcome, outcome != UpsertOutcome::Unchanged))
        })
    }

    /// Remove by case-insensitive name; `Ok(false)` if absent.
    pub fn remove(&self, name: &str) -> Result<bool> {
        let key = fold(name.trim());
        self.mutate(|list| {
            let before = list.len();
            list.retain(|p| fold(&p.name) != key);
            let removed = list.len() != before;
            Ok((removed, removed))
        })
    }

    /// Lock, re-read, apply `f` (returns result + "changed"), atomically write if changed.
    fn mutate<R>(&self, f: impl FnOnce(&mut Vec<Profile>) -> Result<(R, bool)>) -> Result<R> {
        let mut cache = self.cache();
        let dir = self.path.parent().unwrap_or(Path::new("."));
        fs::create_dir_all(dir)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(self.path.with_extension("json.lock"))?;
        flock_exclusive(&lock)?;
        let mut stamp = file_stamp(&self.path)?;
        let mut list = read_store(&self.path)?;
        let (result, changed) = f(&mut list)?;
        if changed {
            list.sort_by_key(|p| fold(&p.name));
            write_atomic(&self.path, &list)?;
            // On failure the stamp is None, which forces a re-read on the next reload.
            stamp = file_stamp(&self.path).unwrap_or(None);
        }
        *cache = Cache { list, stamp };
        drop(lock); // closing the descriptor releases the flock
        Ok(result)
    }
}

fn check_conflicts(list: &[Profile], p: &Profile, same_name: Option<&str>) -> Result<()> {
    let own = same_name.map(fold);
    for other in list.iter().filter(|o| Some(fold(&o.name)) != own) {
        if p.steam_app_id != 0 && other.steam_app_id == p.steam_app_id {
            return Err(ProfileError::Conflict(format!(
                "Steam App ID {} is already used by \"{}\"",
                p.steam_app_id, other.name
            )));
        }
        if !p.executable.is_empty() && fold(&other.executable) == fold(&p.executable) {
            return Err(ProfileError::Conflict(format!(
                "executable {} is already used by \"{}\"",
                p.executable, other.name
            )));
        }
    }
    Ok(())
}

fn flock_exclusive(f: &File) -> io::Result<()> {
    loop {
        // SAFETY: valid open descriptor owned by `f` for the duration of the call.
        if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(());
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

fn read_store(path: &Path) -> Result<Vec<Profile>> {
    let raw = match config::read_document(path) {
        Ok(Some(raw)) => raw,
        Ok(None) => return Ok(Vec::new()),
        Err(e) if e.kind() == io::ErrorKind::InvalidData => {
            return Err(ProfileError::Corrupt(e.to_string()));
        }
        Err(e) => return Err(e.into()),
    };
    let parsed: StoreFile =
        serde_json::from_slice(&raw).map_err(|e| ProfileError::Corrupt(e.to_string()))?;
    if parsed.version > FORMAT_VERSION {
        return Err(ProfileError::Corrupt(format!(
            "unsupported format version {}",
            parsed.version
        )));
    }
    if parsed.profiles.len() > MAX_PROFILES {
        return Err(ProfileError::Corrupt("too many profiles".into()));
    }
    let mut out: Vec<Profile> = Vec::with_capacity(parsed.profiles.len());
    for p in parsed.profiles {
        let p = p
            .normalized()
            .map_err(|e| ProfileError::Corrupt(e.to_string()))?;
        if out.iter().any(|o| fold(&o.name) == fold(&p.name)) {
            return Err(ProfileError::Corrupt(format!(
                "duplicate name \"{}\"",
                p.name
            )));
        }
        check_conflicts(&out, &p, None).map_err(|e| ProfileError::Corrupt(e.to_string()))?;
        out.push(p);
    }
    out.sort_by_key(|p| fold(&p.name));
    Ok(out)
}

fn write_atomic(path: &Path, list: &[Profile]) -> Result<()> {
    #[derive(Serialize)]
    struct Out<'a> {
        version: u32,
        profiles: &'a [Profile],
    }
    let bytes = serde_json::to_vec_pretty(&Out {
        version: FORMAT_VERSION,
        profiles: list,
    })
    .map_err(|e| ProfileError::Invalid(e.to_string()))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(ProfileError::Invalid("profiles exceed 4 MiB".into()));
    }
    config::write_atomic(path, &bytes).map_err(Into::into)
}

const USAGE: &str = "\
usage: vitals-monitor --profiles <command>

  list                     print all profiles (name and match keys) as JSON
  show NAME                print one full profile as JSON
  save NAME SELECTOR       snapshot the current settings into profile NAME
                           SELECTOR is steam:APPID (nonzero) or exe:BASENAME
  remove NAME              delete a profile
  help                     show this text";

enum CliError {
    Usage(String),
    Failed(String),
}

impl From<ProfileError> for CliError {
    fn from(e: ProfileError) -> Self {
        Self::Failed(e.to_string())
    }
}

/// CLI entry point. `args` are the arguments after `--profiles` (no program name). Prints JSON
/// or a status line to stdout and errors to stderr; returns the process exit code
/// (0 ok, 1 failure, 2 usage error).
pub fn run(args: impl Iterator<Item = OsString>) -> i32 {
    let args: Option<Vec<String>> = args.map(|a| a.into_string().ok()).collect();
    let Some(args) = args else {
        eprintln!("error: arguments must be valid UTF-8");
        return 2;
    };
    let result = ProfileStore::open_default()
        .map_err(CliError::from)
        .and_then(|store| execute(&store, Config::load, &args));
    match result {
        Ok(out) => {
            println!("{out}");
            0
        }
        Err(CliError::Usage(m)) => {
            eprintln!("error: {m}\n\n{USAGE}");
            2
        }
        Err(CliError::Failed(m)) => {
            eprintln!("error: {m}");
            1
        }
    }
}

fn execute(
    store: &ProfileStore,
    load_config: impl FnOnce() -> io::Result<Config>,
    args: &[String],
) -> std::result::Result<String, CliError> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["help" | "-h" | "--help"] => Ok(USAGE.into()),
        ["list"] => {
            let rows: Vec<_> = store
                .list()
                .into_iter()
                .map(|p| {
                    serde_json::json!({
                        "name": p.name,
                        "steam_app_id": p.steam_app_id,
                        "executable": p.executable,
                    })
                })
                .collect();
            Ok(serde_json::to_string_pretty(&rows).expect("plain JSON values serialize"))
        }
        ["show", name] => {
            let p = store
                .get(name)
                .ok_or_else(|| CliError::Failed(format!("no profile named \"{name}\"")))?;
            Ok(serde_json::to_string_pretty(&p).expect("profiles serialize"))
        }
        ["save", name, selector] => {
            let (app_id, exe) = parse_selector(selector)?;
            let config = load_config()
                .map_err(|e| CliError::Failed(format!("cannot load settings: {e}")))?;
            let outcome = store.upsert_from_config(name, app_id, &exe, &config)?;
            let verb = match outcome {
                UpsertOutcome::Created => "created",
                UpsertOutcome::Updated => "updated",
                UpsertOutcome::Unchanged => "unchanged",
            };
            Ok(format!("{verb} profile \"{}\"", name.trim()))
        }
        ["remove", name] => {
            if store.remove(name)? {
                Ok(format!("removed profile \"{}\"", name.trim()))
            } else {
                Err(CliError::Failed(format!("no profile named \"{name}\"")))
            }
        }
        [] => Err(CliError::Usage("missing command".into())),
        [cmd, ..] if ["list", "show", "save", "remove"].contains(cmd) => Err(CliError::Usage(
            format!("wrong number of arguments for `{cmd}`"),
        )),
        [cmd, ..] => Err(CliError::Usage(format!("unknown command `{cmd}`"))),
    }
}

/// `steam:1234` -> (1234, ""), `exe:name.exe` -> (0, "name.exe").
fn parse_selector(sel: &str) -> std::result::Result<(u32, String), CliError> {
    let bad = || {
        CliError::Usage(format!(
            "bad selector `{sel}`: expected steam:APPID (nonzero) or exe:BASENAME"
        ))
    };
    match sel.split_once(':').ok_or_else(bad)? {
        ("steam", id) => match id.parse::<u32>() {
            Ok(id) if id != 0 => Ok((id, String::new())),
            _ => Err(bad()),
        },
        ("exe", exe) if !exe.trim().is_empty() => Ok((0, exe.to_owned())),
        _ => Err(bad()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Metric;
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct Dir(PathBuf);
    impl Dir {
        fn new() -> Self {
            let d = env::temp_dir().join(format!(
                "vm-profiles-{}-{}",
                std::process::id(),
                TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&d).unwrap();
            Self(d)
        }
        fn file(&self) -> PathBuf {
            self.0.join("vitals-monitor/profiles.json")
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn cfg() -> Config {
        let mut c = Config {
            style: Style::Bars,
            columns: 2,
            width: 520,
            x: 40,
            y: 60,
            corner: 2,
            hover_hide: false,
            timing_path: "/games/a/frame_timing.txt".into(),
            gnumon: "/opt/gnumon-cli".into(),
            ..Config::default()
        };
        c.tiles.reverse();
        c.tiles[0].enabled = false;
        c.tiles[1].fields[0].enabled = false;
        c
    }

    #[test]
    fn snapshot_copies_layout_fields_only() {
        let c = cfg();
        let p =
            Profile::from_config("  Wuwa ", 0, r"C:\Games\Client-Win64-Shipping.exe", &c).unwrap();
        assert_eq!(p.name, "Wuwa");
        assert_eq!(p.executable, "Client-Win64-Shipping.exe");
        let base = Config {
            target: "other.exe".into(),
            auto_detect: true,
            overlay: true,
            auto_show: false,
            css: "x{}".into(),
            blacklist: vec![crate::config::BlacklistEntry {
                name: "b".into(),
                enabled: true,
            }],
            ..Config::default()
        };
        let out = p.apply_to(&base);
        assert_eq!(
            serde_json::to_value(&out.tiles).unwrap(),
            serde_json::to_value(&c.tiles).unwrap()
        );
        assert_eq!(out.tiles[0].metric, c.tiles[0].metric);
        assert_eq!(
            (out.columns, out.width, out.x, out.y, out.corner),
            (2, 520, 40, 60, 2)
        );
        assert_eq!(out.style, Style::Bars);
        let mut older = p.clone();
        older.settings.style = None;
        assert_eq!(older.apply_to(&base).style, base.style);
        assert!(!out.hover_hide);
        assert_eq!(out.timing_path, "/games/a/frame_timing.txt");
        assert_eq!(out.gnumon, "/opt/gnumon-cli");
        assert_eq!(out.target, "other.exe");
        assert!(out.auto_detect && out.overlay && !out.auto_show);
        assert_eq!(out.css, "x{}");
        assert_eq!(out.blacklist.len(), 1);
        // base untouched
        assert_eq!(base.columns, 1);
    }

    #[test]
    fn apply_clamps_like_config_parse() {
        let mut p = Profile::from_config("a", 5, "", &Config::default()).unwrap();
        p.settings.width = 99999;
        p.settings.columns = 0;
        p.settings.tiles.truncate(2);
        let out = p.apply_to(&Config::default());
        assert_eq!((out.width, out.columns), (1000, 1));
        assert_eq!(out.tiles.len(), Metric::ALL.len());
    }

    #[test]
    fn validation() {
        let c = Config::default();
        assert!(Profile::from_config("", 1, "", &c).is_err());
        assert!(Profile::from_config("  ", 1, "", &c).is_err());
        assert!(Profile::from_config("a\nb", 1, "", &c).is_err());
        assert!(Profile::from_config(&"x".repeat(65), 1, "", &c).is_err());
        assert!(
            Profile::from_config("ok", 0, "", &c).is_err(),
            "needs a key"
        );
        assert!(Profile::from_config("ok", 0, "dir/", &c).is_err());
        assert!(Profile::from_config("ok", 0, "a\0b", &c).is_err());
        assert!(Profile::from_config("ok", 0, "a.exe", &c).is_ok());
    }

    fn named(name: &str, app: u32, exe: &str) -> Profile {
        Profile::from_config(name, app, exe, &Config::default()).unwrap()
    }

    #[test]
    fn matching_priority_and_case() {
        let list = vec![named("exe", 0, "Game.EXE"), named("app", 42, "other.exe")];
        assert_eq!(match_profile(&list, 42, "game.exe").unwrap().name, "app");
        assert_eq!(match_profile(&list, 0, "game.exe").unwrap().name, "exe");
        assert_eq!(match_profile(&list, 7, "/x/GAME.exe").unwrap().name, "exe");
        assert_eq!(
            match_profile(&list, 0, r"C:\a\GAME.EXE").unwrap().name,
            "exe"
        );
        assert!(match_profile(&list, 0, "").is_none());
        assert!(match_profile(&list, 7, "nope.exe").is_none());
        // App ID 0 never matches a profile without an App ID.
        assert!(match_profile(&[named("e", 0, "a.exe")], 0, "b.exe").is_none());
    }

    #[test]
    fn crud_persists_and_lists_sorted() {
        let d = Dir::new();
        let s = ProfileStore::open(d.file()).unwrap();
        assert!(s.list().is_empty());
        assert!(!d.file().exists(), "open does not create files");
        let c = cfg();
        assert_eq!(
            s.upsert_from_config("beta", 2, "", &c).unwrap(),
            UpsertOutcome::Created
        );
        assert_eq!(
            s.upsert_from_config("Alpha", 0, "a.exe", &c).unwrap(),
            UpsertOutcome::Created
        );
        assert_eq!(
            s.upsert_from_config("ALPHA", 0, "a.exe", &c).unwrap(),
            UpsertOutcome::Updated
        );
        assert_eq!(
            s.upsert_from_config("ALPHA", 0, "a.exe", &c).unwrap(),
            UpsertOutcome::Unchanged
        );
        let names: Vec<_> = s.list().into_iter().map(|p| p.name).collect();
        assert_eq!(names, ["ALPHA", "beta"]);

        let s2 = ProfileStore::open(d.file()).unwrap();
        assert_eq!(s2.list(), s.list());
        assert!(s2.get("beta").is_some());
        assert!(s2.remove("BETA").unwrap());
        assert!(!s2.remove("beta").unwrap());
        assert_eq!(s.list().len(), 2, "stale until reload");
        s.reload().unwrap();
        assert_eq!(s.list().len(), 1);

        let matched = s.find_match(0, "A.EXE").unwrap();
        assert_eq!(matched.name, "ALPHA");
        assert_eq!(matched.apply_to(&Config::default()).width, 520);
        assert!(s.find_match(2, "zzz").is_none());
        let leftovers: Vec<_> = fs::read_dir(d.file().parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn conflicts_rejected_without_changes() {
        let d = Dir::new();
        let s = ProfileStore::open(d.file()).unwrap();
        s.upsert(named("one", 10, "one.exe")).unwrap();
        assert!(matches!(
            s.upsert(named("two", 10, "")),
            Err(ProfileError::Conflict(_))
        ));
        assert!(matches!(
            s.upsert(named("two", 0, "ONE.exe")),
            Err(ProfileError::Conflict(_))
        ));
        assert_eq!(s.list().len(), 1);
        // renaming keys of itself is fine
        s.upsert(named("one", 11, "uno.exe")).unwrap();
        assert_eq!(s.find_match(11, "").unwrap().name, "one");
        assert!(s.find_match(10, "one.exe").is_none());
    }

    #[test]
    fn concurrent_writers_lose_nothing() {
        let d = Dir::new();
        let path = d.file();
        let shared = Arc::new(ProfileStore::open(&path).unwrap());
        let mut handles = Vec::new();
        for t in 0..8u32 {
            let store = if t % 2 == 0 {
                shared.clone()
            } else {
                Arc::new(ProfileStore::open(&path).unwrap()) // separate instance, same file
            };
            handles.push(std::thread::spawn(move || {
                for i in 0..5u32 {
                    store
                        .upsert(named(&format!("p{t}-{i}"), 1000 + t * 10 + i, ""))
                        .unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let fresh = ProfileStore::open(&path).unwrap();
        assert_eq!(fresh.list().len(), 40);
        shared.reload().unwrap();
        assert_eq!(shared.list().len(), 40);
    }

    #[test]
    fn corrupt_store_is_reported_and_preserved() {
        let d = Dir::new();
        fs::create_dir_all(d.file().parent().unwrap()).unwrap();
        fs::write(d.file(), b"{ not json").unwrap();
        assert!(matches!(
            ProfileStore::open(d.file()),
            Err(ProfileError::Corrupt(_))
        ));

        let good = ProfileStore::open(d.0.join("other.json")).unwrap();
        good.upsert(named("x", 1, "")).unwrap();
        fs::write(good.path(), b"garbage").unwrap();
        assert!(good.upsert(named("y", 2, "")).is_err());
        assert_eq!(fs::read(good.path()).unwrap(), b"garbage");
        assert_eq!(good.list().len(), 1, "cache kept after failed reload");

        fs::write(d.file(), br#"{"version":99,"profiles":[]}"#).unwrap();
        assert!(ProfileStore::open(d.file()).is_err());
        fs::write(
            d.file(),
            br#"{"profiles":[{"name":"","steam_app_id":1,"settings":{}}]}"#,
        )
        .unwrap();
        assert!(ProfileStore::open(d.file()).is_err());
    }

    #[test]
    fn default_path_follows_xdg() {
        assert_eq!(
            path_from(Some("/x".into()), Some("/h".into())),
            PathBuf::from("/x/vitals-monitor/profiles.json")
        );
        assert_eq!(
            path_from(Some("".into()), Some("/h".into())),
            PathBuf::from("/h/.config/vitals-monitor/profiles.json")
        );
    }

    #[test]
    fn reload_skips_unchanged_file_and_creates_nothing() {
        let d = Dir::new();
        let s = ProfileStore::open(d.file()).unwrap();
        assert!(!s.reload().unwrap());
        assert!(!d.0.join("vitals-monitor").exists(), "reads create nothing");

        s.upsert(named("a", 1, "")).unwrap();
        assert!(!s.reload().unwrap(), "own write is already cached");

        let other = ProfileStore::open(d.file()).unwrap();
        other.upsert(named("b", 2, "")).unwrap();
        assert!(
            s.reload().unwrap(),
            "atomic replacement by another instance"
        );
        assert_eq!(s.list().len(), 2);
        assert!(!s.reload().unwrap());

        other.remove("a").unwrap();
        other.remove("b").unwrap();
        assert!(s.reload().unwrap());
        assert!(s.list().is_empty());
    }

    fn cli(store: &ProfileStore, args: &[&str]) -> std::result::Result<String, (bool, String)> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        execute(store, || Ok(cfg()), &args).map_err(|e| match e {
            CliError::Usage(m) => (true, m),
            CliError::Failed(m) => (false, m),
        })
    }

    #[test]
    fn cli_commands() {
        let d = Dir::new();
        let s = ProfileStore::open(d.file()).unwrap();
        assert_eq!(cli(&s, &["list"]).unwrap().trim(), "[]");
        assert!(
            cli(&s, &["save", "Wuwa", "exe:Client.exe"])
                .unwrap()
                .starts_with("created")
        );
        assert!(
            cli(&s, &["save", "Wuwa", "exe:Client.exe"])
                .unwrap()
                .starts_with("unchanged")
        );
        assert!(
            cli(&s, &["save", "Wuwa", "steam:3513350"])
                .unwrap()
                .starts_with("updated")
        );

        let list: serde_json::Value = serde_json::from_str(&cli(&s, &["list"]).unwrap()).unwrap();
        assert_eq!(list[0]["name"], "Wuwa");
        assert_eq!(list[0]["steam_app_id"], 3513350);
        let shown: serde_json::Value =
            serde_json::from_str(&cli(&s, &["show", "wuwa"]).unwrap()).unwrap();
        assert_eq!(shown["settings"]["width"], 520);

        assert!(!cli(&s, &["show", "nope"]).unwrap_err().0);
        assert!(cli(&s, &["remove", "WUWA"]).unwrap().starts_with("removed"));
        let (usage, msg) = cli(&s, &["remove", "WUWA"]).unwrap_err();
        assert!(!usage && msg.contains("no profile named"));
    }

    #[test]
    fn cli_usage_errors() {
        let d = Dir::new();
        let s = ProfileStore::open(d.file()).unwrap();
        for args in [
            &[][..],
            &["bogus"],
            &["show"],
            &["save", "n"],
            &["save", "n", "steam:0"],
            &["save", "n", "steam:abc"],
            &["save", "n", "exe:"],
            &["save", "n", "game"],
            &["list", "extra"],
        ] {
            assert!(cli(&s, args).unwrap_err().0, "{args:?}");
        }
        assert!(cli(&s, &["help"]).unwrap().contains("usage"));
        // Invalid names surface as failures, not usage errors, and nothing is written.
        assert!(!cli(&s, &["save", " ", "exe:a.exe"]).unwrap_err().0);
        assert!(s.list().is_empty());
    }

    #[test]
    fn profile_json_roundtrip() {
        let p = named("rt", 3, "rt.exe");
        let back: Profile = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(back, p);
    }

    #[test]
    fn oversized_profiles_preserve_the_previous_readable_store() {
        let dir = Dir::new();
        let p = dir.file();
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        let mut config = cfg();
        config.timing_path = "遊".repeat(4000);
        config.gnumon = "戲".repeat(4000);
        let items = (1..=180)
            .map(|i| Profile::from_config(&i.to_string(), i, "", &config).unwrap())
            .collect::<Vec<_>>();
        write_atomic(&p, &items[..1]).unwrap();
        assert!(matches!(
            write_atomic(&p, &items),
            Err(ProfileError::Invalid(_))
        ));
        assert_eq!(read_store(&p).unwrap(), items[..1]);
    }
}
