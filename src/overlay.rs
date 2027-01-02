use crate::i18n::{tr, trf};
use crate::xoverlay::{self, Placement, XOverlay};
use crate::{
    config::{Config, Metric, Style, Tile},
    frames::{self, FrameTail, Frames, Game, GameProbe},
    gnumon::{self, Gnumon},
    hover::Hover,
    profiles::ProfileStore,
    readout::{self, Readout},
    recording::{Finalization, OutputSource, Recorder, RecordingOptions, Sample},
    status::{
        self, Detection, GnumonState, NgxState, Origin, Process, ProfileState, RecordingReport,
        Source, Status,
    },
    system::SystemClient,
    trim,
};
use gtk::{
    Application, DrawingArea, Grid, Label, Orientation, Window, gio,
    glib::{self, ControlFlow},
    prelude::*,
};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    path::Path,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

/// When, average and peak (ms). NaN values mark a gap: frame data stopped there.
type Points = VecDeque<(Instant, f64, f64)>;
type History = Rc<RefCell<Points>>;
const SPAN: Duration = Duration::from_secs(30);

/// Everything `rebuild` turns into widgets or surface geometry.
#[derive(PartialEq)]
struct Layout {
    tiles: Vec<Tile>,
    style: Style,
    columns: u32,
    width: i32,
    x: i32,
    y: i32,
    corner: u32,
    // A stylesheet change can shrink the HUD, which needs the resize that `rebuild` requests.
    css: String,
    // Labels are written when the body is built.
    language: String,
}

impl Layout {
    fn of(config: &Config) -> Self {
        Self {
            tiles: config.tiles.clone(),
            style: config.style,
            columns: config.columns,
            width: config.width,
            x: config.x,
            y: config.y,
            corner: config.corner,
            css: config.css.clone(),
            language: config.language.clone(),
        }
    }
}

/// Only detection inputs cross the worker boundary. Never copy the stylesheet
/// or the entire tile layout into a periodic job.
#[derive(PartialEq, Eq)]
enum Search {
    Auto(Vec<String>),
    Named(String),
}

impl Search {
    fn from_config(config: &Config) -> Self {
        if config.auto_detect {
            Self::Auto(
                config
                    .blacklist
                    .iter()
                    .filter(|e| e.enabled && !e.name.is_empty())
                    .map(|e| e.name.clone())
                    .collect(),
            )
        } else {
            Self::Named(config.target.clone())
        }
    }

    /// `hold` keeps a valid automatic choice even if a better one appears.
    fn run(&self, probe: &mut GameProbe, hold: bool) -> Option<Game> {
        let pid = match self {
            Self::Auto(names) => {
                probe.find_any(&names.iter().map(String::as_str).collect::<Vec<_>>(), hold)
            }
            Self::Named(name) => probe.find(name),
        }?;
        // exec can change the basename and Steam ID without changing PID/start time.
        probe.identify(pid)
    }
}

pub struct Overlay {
    window: Window,
    /// Places the window where there is no layer-shell.
    xoverlay: Option<Rc<XOverlay>>,
    content: gtk::Box,
    readouts: HashMap<Metric, Readout>,
    graph: Option<DrawingArea>,
    frame_caption: Option<(Option<Label>, Option<Label>)>,
    frame_waiting: Option<Label>,
    history: History,
    tail: FrameTail,
    gnumon: Gnumon,
    search: Arc<Search>,
    probe: GameProbe,
    scanning: bool,
    scan_epoch: u64,
    system: SystemClient,
    /// The settings as saved or previewed, with no profile applied. Detection, the enable flags
    /// and previews read this one.
    base: Config,
    /// What the HUD shows: `base` with the matching game profile applied.
    config: Config,
    pid: Option<u32>,
    /// The tracked process and most recently observed executable.
    game: Option<Game>,
    profiles: Option<ProfileStore>,
    profile: ProfileState,
    /// When the profile store may be opened again after it failed to open.
    profiles_retry: Option<Instant>,
    recorder: Recorder,
    last_recording: Option<Finalization>,
    last_system: Option<Instant>,
    preview: bool,
    sampler: Option<glib::SourceId>,
    hover: Rc<Hover>,
    captured: Option<bool>,
    built: Option<Layout>,
    /// Where the FPS tile's numbers came from at the last sample, for diagnostics.
    origin: status::Frames,
    trimming: Trimming,
}

/// Upkeep of the timing log between games.
#[derive(Default)]
struct Trimming {
    next: Option<Instant>,
    /// The log of the last game, which a profile may have chosen.
    played: Option<String>,
    /// The last problem, reported once.
    problem: Option<String>,
}

const TRIM_CHECK: Duration = Duration::from_secs(60);

impl Overlay {
    pub fn new(app: &Application, config: Config) -> Result<Rc<RefCell<Self>>, &'static str> {
        // On X11 an override-redirect window stands in for the layer surface; see `xoverlay`.
        let x11 = xoverlay::active();
        if !x11 && !gtk4_layer_shell::is_supported() {
            return Err(tr(
                "遊戲內面板需要支援 layer-shell 的 Wayland 桌面（例如 niri、Hyprland、Sway 或 KDE Plasma），或提供 XWayland 的桌面（例如 GNOME）。",
            ));
        }
        let window = Window::new();
        window.set_application(Some(app));
        window.set_title(Some("Vitals Monitor overlay"));
        window.set_decorated(false);
        window.set_focusable(false);
        window.add_css_class("hud-surface");
        if !x11 {
            // The protocol places this surface above fullscreen windows without taking focus.
            window.init_layer_shell();
            window.set_layer(Layer::Overlay);
            window.set_exclusive_zone(0);
            // The HUD never takes keyboard focus, whatever the compositor's default for layers.
            window.set_keyboard_mode(KeyboardMode::None);
        }
        let content = gtk::Box::new(Orientation::Vertical, 0);
        content.add_css_class("hud");
        // At zero opacity the body renders nothing, so GTK would skip the buffer commit and the
        // previous frame (and its input region) would stay on screen. A fully transparent
        // drawing area underneath always produces a render node, so every change is committed.
        let transparent_base = DrawingArea::new();
        transparent_base.set_draw_func(|_, cr, _, _| {
            cr.set_source_rgba(0., 0., 0., 0.);
            let _ = cr.paint();
        });
        let surface_root = gtk::Overlay::new();
        surface_root.set_child(Some(&transparent_base));
        surface_root.add_overlay(&content);
        // The body alone determines the window size.
        surface_root.set_measure_overlay(&content, true);
        window.set_child(Some(&surface_root));
        let hover = Hover::attach(&window, &content, config.hover_hide);
        let xoverlay = if x11 {
            let xoverlay = XOverlay::attach(&window).ok_or(tr("無法建立 XWayland 面板視窗。"))?;
            let weak = Rc::downgrade(&hover);
            xoverlay.on_placed(move |origin| {
                if let Some(hover) = weak.upgrade() {
                    hover.placed(origin);
                }
            });
            Some(xoverlay)
        } else {
            None
        };
        let overlay = Rc::new(RefCell::new(Self {
            window,
            xoverlay,
            content,
            readouts: HashMap::new(),
            graph: None,
            frame_caption: None,
            frame_waiting: None,
            history: Rc::default(),
            tail: FrameTail::default(),
            gnumon: Gnumon::default(),
            search: Arc::new(Search::from_config(&config)),
            probe: GameProbe::default(),
            scanning: false,
            scan_epoch: 0,
            system: SystemClient::new(&config),
            base: config.clone(),
            config,
            pid: None,
            game: None,
            profiles: None,
            profile: ProfileState::default(),
            profiles_retry: None,
            recorder: Recorder::new(),
            last_recording: None,
            last_system: None,
            preview: false,
            sampler: None,
            hover,
            captured: None,
            built: None,
            origin: status::Frames::default(),
            trimming: Trimming::default(),
        }));

        // GTK windows and handlers can outlive the main loop. Explicitly drain
        // writes before process exit, even when the HUD is currently unmapped.
        let shutdown_hud = Rc::downgrade(&overlay);
        app.connect_shutdown(move |_| {
            if let Some(hud) = shutdown_hud.upgrade() {
                let mut hud = hud.borrow_mut();
                drop(hud.last_recording.take());
                drop(std::mem::take(&mut hud.recorder));
            }
        });
        let weak = Rc::downgrade(&overlay);
        glib::timeout_add_local(Duration::from_secs(2), move || {
            let Some(overlay) = weak.upgrade() else {
                return ControlFlow::Break;
            };
            Self::refresh(&overlay);
            Self::trim_log(&overlay);
            ControlFlow::Continue
        });
        Ok(overlay)
    }

    /// Takes the settings as saved or previewed; the matching game profile is applied on top.
    pub fn configure(this: &Rc<RefCell<Self>>, config: Config) {
        {
            let mut hud = this.borrow_mut();
            hud.scan_epoch = hud.scan_epoch.wrapping_add(1);
            let search = Search::from_config(&config);
            let changed = *hud.search != search;
            if changed {
                hud.search = Arc::new(search);
            }
            hud.base = config;
            if hud.recorder.is_active() && !hud.preview {
                // Resuming a recording must validate the selected game before its next row.
                hud.detect_now();
            } else if changed {
                hud.track(None);
            }
            hud.reapply();
        }
        Self::refresh(this);
    }

    pub fn set_preview(this: &Rc<RefCell<Self>>, enabled: bool, config: Config) {
        {
            let mut hud = this.borrow_mut();
            let changed = std::mem::replace(&mut hud.preview, enabled) != enabled;
            if changed && hud.recorder.is_active() {
                hud.reset_tail();
                hud.gnumon.stop();
            }
        }
        Self::configure(this, config);
    }

    /// Starts recording the tracked game, which is looked for now even if the HUD is off. Nothing
    /// is recorded without this call, and never while previewing.
    pub fn record_start(this: &Rc<RefCell<Self>>) -> Result<RecordingReport, String> {
        {
            let mut hud = this.borrow_mut();
            if hud.recorder.is_active() {
                return Err(tr("已在錄製中").into());
            }
            if hud.preview {
                return Err(tr("預覽中無法錄製，請先關閉預覽").into());
            }
            if hud.saving() {
                return Err(tr("正在儲存上次錄製，請稍後再試").into());
            }
            hud.detect_now();
            let Some(game) = hud.game.clone() else {
                return Err(tr("找不到遊戲程序，無法開始錄製。請先啟動遊戲。").into());
            };
            // Rows already in the log are history: read them unkept before collection begins.
            hud.reset_tail();
            let timing = hud.config.timing_path.clone();
            let _ = hud.tail.sample(Path::new(&timing));
            hud.tail.collect_raw(true);
            let started = hud.recorder.start(RecordingOptions {
                game: Some(game.exe.clone()),
                game_key: Some(game.key()),
                pid: Some(game.pid()),
                steam_app_id: Some(game.steam_app_id).filter(|id| *id != 0),
                ..RecordingOptions::default()
            });
            if let Err(e) = started {
                hud.tail.collect_raw(false);
                return Err(trf("無法開始錄製：{0}", &[&e]));
            }
            hud.ensure_sampler(this);
        }
        Self::refresh(this);
        Ok(this.borrow().record_status())
    }

    /// Stop collecting immediately. The report exposes saving until the summary is durable.
    pub fn record_stop(this: &Rc<RefCell<Self>>) -> RecordingReport {
        {
            let mut hud = this.borrow_mut();
            if let Some(summary) = hud.recorder.finish_async() {
                hud.finished(summary);
            }
        }
        Self::refresh(this);
        this.borrow().record_status()
    }

    fn saving(&self) -> bool {
        self.last_recording
            .as_ref()
            .is_some_and(|task| task.summary().is_none())
    }

    pub fn record_status(&self) -> RecordingReport {
        let last = self
            .last_recording
            .as_ref()
            .and_then(Finalization::summary)
            .cloned();
        RecordingReport {
            active: self.recorder.is_active(),
            saving: self.last_recording.is_some() && last.is_none(),
            current: self.recorder.status(),
            last,
        }
    }

    fn finished(&mut self, summary: Finalization) {
        self.tail.collect_raw(false);
        self.last_recording = Some(summary);
    }

    /// A fresh frame log reader. A recording in progress keeps collecting from the new file.
    fn reset_tail(&mut self) {
        self.tail = FrameTail::default();
        self.history.borrow_mut().clear();
        if self.recorder.is_active() && !self.preview {
            let timing = self.config.timing_path.clone();
            let _ = self.tail.sample(Path::new(&timing));
            self.tail.collect_raw(true);
        }
    }

    /// Recomputes the effective settings from `base`, the tracked game and the profile store, and
    /// applies them. Cheap when nothing that matters changed.
    fn reapply(&mut self) {
        // A preview shows the settings being edited, so no profile applies to it.
        let matched = match (&self.game, &self.profiles, self.preview) {
            (Some(game), Some(store), false) => {
                resolve_profile(store, &self.base, game.steam_app_id, &game.exe)
            }
            _ => None,
        };
        let config = match matched {
            Some((name, by, config)) => {
                self.profile.active = Some(name);
                self.profile.matched_by = Some(by);
                config
            }
            None => {
                self.profile.active = None;
                self.profile.matched_by = None;
                self.base.clone()
            }
        };
        self.set_effective(config);
    }

    fn set_effective(&mut self, config: Config) {
        if self.config.timing_path != config.timing_path {
            self.config.timing_path.clone_from(&config.timing_path);
            self.reset_tail();
        }
        if self.config.gnumon != config.gnumon {
            self.gnumon.stop();
        }
        self.system.configure(&config);
        crate::i18n::set(&config.language);
        let layout = Layout::of(&config);
        self.config = config;
        self.last_system = None;
        if self.built.as_ref() != Some(&layout) {
            self.rebuild();
            self.built = Some(layout);
        }
    }

    /// Keeps the store current and says whether it changed what matches. Opening and reloading
    /// cost one `stat` while the file is unchanged.
    fn sync_profiles(&mut self) -> bool {
        match &self.profiles {
            Some(store) => match store.reload() {
                Ok(changed) => {
                    self.profile.error = None;
                    changed
                }
                // The last good profiles stay in effect; the problem is reported.
                Err(e) => {
                    self.profile.error = Some(e.to_string());
                    false
                }
            },
            None if self.profiles_retry.is_none_or(|t| Instant::now() >= t) => {
                match ProfileStore::open_default() {
                    Ok(store) => {
                        self.profiles = Some(store);
                        self.profile.error = None;
                        true
                    }
                    Err(e) => {
                        self.profile.error = Some(e.to_string());
                        self.profiles_retry = Some(Instant::now() + Duration::from_secs(10));
                        false
                    }
                }
            }
            None => false,
        }
    }

    fn detecting(&self) -> bool {
        self.base.overlay || self.preview || self.recorder.is_active()
    }

    /// User-initiated recording needs an immediate answer even with the HUD off.
    fn detect_now(&mut self) {
        self.scan_epoch = self.scan_epoch.wrapping_add(1);
        let game = self.search.run(&mut self.probe, self.recorder.is_active());
        self.track(game);
    }

    fn track(&mut self, game: Option<Game>) {
        let moved = self.game != game;
        // A preview can have observed a game change already, so compare the session
        // key even on the first unchanged scan after a preview.
        if !self.preview
            && self.recorder.is_active()
            && let Some(summary) = self
                .recorder
                .game_changed(game.as_ref().map(Game::key).as_deref())
        {
            self.finished(summary);
        }
        if self.game.is_some() && !self.preview {
            self.trimming.played = Some(self.config.timing_path.clone());
        }
        self.pid = game.as_ref().map(Game::pid);
        self.game = game;
        if moved {
            self.system.game_changed();
            self.reset_tail();
            self.gnumon.stop();
            self.origin = status::Frames::default();
        }
        let mut changed = moved;
        if self.game.is_some() && !self.preview {
            changed |= self.sync_profiles();
        }
        if changed {
            self.reapply();
        }
    }

    /// A snapshot of the sources and process already tracked by the HUD.
    pub fn status(&self) -> Status {
        let sampling = self.sampler.is_some();
        let recording = self.recorder.is_active();
        let active = self.base.overlay || self.preview || recording;
        let auto = self.base.auto_detect;
        let name = match &self.game {
            Some(game) if auto => Some(game.exe.clone()),
            _ if auto => None,
            _ => Some(self.base.target.clone()),
        };
        let detection = match (active, self.pid) {
            (false, _) => Detection::Inactive,
            (true, None) => Detection::Searching,
            (true, Some(_)) => Detection::Found,
        };
        let wants_frames = recording || wants_frames(&self.config);
        let wants_output =
            (recording && !self.preview) || self.config.wants_field(Metric::Fps, "output");
        let ms = |t: std::time::Duration| t.as_millis() as u64;

        let tail = self.tail.health();
        let ngx_state = if !wants_frames {
            NgxState::NotRequested
        } else if self.pid.is_none() {
            NgxState::WaitingForGame
        } else if !sampling {
            NgxState::Idle
        } else if tail.ok {
            NgxState::Ok
        } else {
            match tail.fault {
                frames::Fault::Missing => NgxState::Missing,
                frames::Fault::Unreadable => NgxState::Unreadable,
                frames::Fault::Stale(_) => NgxState::Stale,
                frames::Fault::NoData => NgxState::NoData,
            }
        };
        let mut ngx = Source::new(ngx_state, &self.config.timing_path)
            .sampled(tail.last_ok.map(|t| ms(t.elapsed())));
        if let (NgxState::Stale, frames::Fault::Stale(idle)) = (ngx_state, tail.fault) {
            ngx.file_age_ms = Some(ms(idle));
        }

        let capture = self.gnumon.health();
        let gnumon_state = if !wants_output {
            GnumonState::NotRequested
        } else if self.pid.is_none() {
            GnumonState::WaitingForGame
        } else if !sampling {
            GnumonState::Idle
        } else if capture.ok {
            GnumonState::Ok
        } else {
            match capture.fault {
                gnumon::Fault::Unavailable => GnumonState::Unavailable,
                gnumon::Fault::NoRing => GnumonState::NoRing,
                gnumon::Fault::NoData => GnumonState::NoData,
            }
        };
        let gnumon = Source::new(gnumon_state, &self.config.gnumon)
            .sampled(capture.last_ok.map(|t| ms(t.elapsed())));

        Status {
            version: status::VERSION,
            unix_ms: status::now_ms(),
            sampling,
            preview: self.preview,
            process: Process {
                detection,
                mode: if auto { "auto" } else { "target" },
                name,
                pid: self.pid,
                steam_app_id: self
                    .game
                    .as_ref()
                    .map(|g| g.steam_app_id)
                    .filter(|id| *id != 0),
            },
            ngx,
            gnumon,
            frames: self.origin,
            profile: self.profile.clone(),
            recording: self.record_status(),
        }
    }

    /// Cuts the timing log down if the user set a limit and no game is running. [`trim`] makes sure
    /// that nothing else uses the file.
    fn trim_log(this: &Rc<RefCell<Self>>) {
        let mut hud = this.borrow_mut();
        let limit = hud.base.timing_log_limit_mb;
        let now = Instant::now();
        // A preview shows settings that were not saved, which must not remove anything.
        if limit == 0
            || hud.preview
            || hud.pid.is_some()
            || hud.recorder.is_active()
            || hud.trimming.next.is_some_and(|at| now < at)
        {
            return;
        }
        hud.trimming.next = Some(now + TRIM_CHECK);
        let mut paths = vec![hud.base.timing_path.clone()];
        paths.extend(hud.trimming.played.clone().filter(|p| *p != paths[0]));
        paths.retain(|path| !path.is_empty());
        let weak = Rc::downgrade(this);
        drop(hud);
        let task = gio::spawn_blocking(move || {
            let mut problem = None;
            for path in paths {
                match trim::trim(Path::new(&path), limit) {
                    Ok(Some((before, after))) => eprintln!(
                        "Trimmed {path} from {} to {} MiB",
                        before >> 20,
                        after >> 20
                    ),
                    Ok(None) => (),
                    Err(e) => problem = Some(format!("Cannot trim {path}: {e}")),
                }
            }
            problem
        });
        glib::spawn_future_local(async move {
            if let Ok(problem) = task.await
                && let Some(hud) = weak.upgrade()
            {
                let mut hud = hud.borrow_mut();
                if problem != hud.trimming.problem {
                    if let Some(problem) = &problem {
                        eprintln!("{problem}");
                    }
                    hud.trimming.problem = problem;
                }
            }
        });
    }

    fn refresh(this: &Rc<RefCell<Self>>) {
        let mut hud = this.borrow_mut();
        if !hud.detecting() {
            hud.track(None);
        } else if !hud.scanning {
            hud.scanning = true;
            let epoch = hud.scan_epoch;
            let mut probe = hud.probe.for_background_scan();
            let search = Arc::clone(&hud.search);
            let hold = hud.recorder.is_active();
            let weak = Rc::downgrade(this);
            let task = gio::spawn_blocking(move || {
                let game = search.run(&mut probe, hold);
                (probe, game)
            });
            glib::spawn_future_local(async move {
                let reply = task.await;
                let Some(this) = weak.upgrade() else { return };
                let mut hud = this.borrow_mut();
                hud.scanning = false;
                if hud.scan_epoch != epoch {
                    // Settings changed or a newer synchronous lookup won. Coalesce
                    // all intervening refreshes into one lookup of the current target.
                    drop(hud);
                    Self::refresh(&this);
                } else if hud.detecting()
                    && let Ok((probe, game)) = reply
                {
                    hud.probe = probe;
                    hud.track(game);
                    hud.present_if_needed(&this);
                }
            });
        }
        hud.present_if_needed(this);
    }

    fn present_if_needed(&mut self, this: &Rc<RefCell<Self>>) {
        let visible =
            self.preview || (self.base.overlay && (!self.base.auto_show || self.pid.is_some()));
        // Sets the input mode before the surface maps.
        let hover = hover_allowed(visible, self.preview, self.config.hover_hide);
        self.hover.set_enabled(hover);
        if visible {
            self.show(this);
        } else {
            self.hide(this);
        }
    }

    /// Maps the surface and starts sampling. Hover hiding only changes opacity and input, so it
    /// never reaches this lifecycle.
    fn show(&mut self, this: &Rc<RefCell<Self>>) {
        if !self.window.is_visible() {
            self.window.present();
        }
        self.ensure_sampler(this);
    }

    /// Starts the 250 ms sampler, which a visible HUD and a recording each need.
    fn ensure_sampler(&mut self, this: &Rc<RefCell<Self>>) {
        if self.sampler.is_some() {
            return;
        }
        self.sample();
        let weak = Rc::downgrade(this);
        self.sampler = Some(glib::timeout_add_local(
            Duration::from_millis(250),
            move || {
                let Some(hud) = weak.upgrade() else {
                    return ControlFlow::Break;
                };
                hud.borrow_mut().sample();
                ControlFlow::Continue
            },
        ));
    }

    /// Unmaps the surface and releases sampling resources, once per visible period. A recording
    /// keeps sampling its game (frames only) without the surface.
    fn hide(&mut self, this: &Rc<RefCell<Self>>) {
        let mapped = self.window.is_visible();
        let recording = self.recorder.is_active();
        if !mapped && self.sampler.is_none() {
            return;
        }
        self.window.set_visible(false);
        if recording {
            if mapped {
                self.system.release();
                self.history.borrow_mut().clear();
                self.last_system = None;
                self.captured = None;
                self.origin = status::Frames::default();
            }
            self.ensure_sampler(this);
            return;
        }
        if let Some(timer) = self.sampler.take() {
            timer.remove();
        }
        self.gnumon.stop();
        self.system.release();
        self.tail = FrameTail::default();
        self.history.borrow_mut().clear();
        self.last_system = None;
        self.captured = None;
        self.origin = status::Frames::default();
        #[cfg(target_env = "gnu")]
        unsafe {
            libc::malloc_trim(0);
        }
    }

    fn rebuild(&mut self) {
        while let Some(child) = self.content.first_child() {
            self.content.remove(&child);
        }
        self.readouts.clear();
        self.captured = None;
        self.graph = None;
        self.frame_caption = None;
        self.frame_waiting = None;
        let style = self.config.style;
        for (other, _) in Style::ALL {
            self.content.remove_css_class(other.class());
        }
        self.content.add_css_class(style.class());
        self.content.set_width_request(if style.has_width() {
            self.config.width
        } else {
            -1
        });
        let right = self.config.corner % 2 == 1;
        let bottom = self.config.corner >= 2;
        if let Some(xoverlay) = &self.xoverlay {
            xoverlay.set_placement(Placement {
                corner: self.config.corner,
                x: self.config.x,
                y: self.config.y,
            });
        } else {
            // Anchor only the two perpendicular corner edges so the SHM surface matches the HUD size.
            self.window.set_anchor(Edge::Left, !right);
            self.window.set_anchor(Edge::Right, right);
            self.window.set_anchor(Edge::Top, !bottom);
            self.window.set_anchor(Edge::Bottom, bottom);
            self.window
                .set_margin(Edge::Left, if right { 0 } else { self.config.x });
            self.window
                .set_margin(Edge::Right, if right { self.config.x } else { 0 });
            self.window
                .set_margin(Edge::Top, if bottom { 0 } else { self.config.y });
            self.window
                .set_margin(Edge::Bottom, if bottom { self.config.y } else { 0 });
        }
        self.content.set_halign(if right {
            gtk::Align::End
        } else {
            gtk::Align::Start
        });
        self.content.set_valign(if bottom {
            gtk::Align::End
        } else {
            gtk::Align::Start
        });
        match self.config.style {
            Style::Bars => self.build_bars(),
            Style::Strip => self.build_strip(),
            Style::Standard | Style::Classic => self.build_table(),
        }
        self.window.set_default_size(1, 1);
        // The new body gets its region from the next layout pass, in the same commit as its
        // first buffer; whatever was known about the pointer belonged to the old one.
        self.hover.reset();
    }

    fn shown_tiles(&self) -> Vec<Tile> {
        let shown = self.config.tiles.iter().filter(|tile| tile.enabled);
        shown.cloned().collect()
    }

    /// Frame rate and frame times on top, then one bar per row.
    fn build_bars(&mut self) {
        let tiles = self.shown_tiles();
        let (lead, rest): (Vec<_>, Vec<_>) = tiles.iter().partition(|tile| leads(tile));
        if !lead.is_empty() {
            let panel = gtk::Box::new(Orientation::Vertical, 4);
            panel.add_css_class("lead");
            let numbers = gtk::Box::new(Orientation::Horizontal, 20);
            panel.append(&numbers);
            for tile in lead {
                let frame = tile.metric == Metric::FrameTime;
                if !frame || tile.wants_field("avg") {
                    let readout = Readout::in_lead(&numbers);
                    self.readouts.insert(tile.metric, readout);
                }
                if frame {
                    self.build_graph(&panel, tile);
                    self.build_captions(&panel, tile);
                }
            }
            if let Some(last) = numbers.last_child()
                && numbers.first_child().as_ref() != Some(&last)
            {
                last.set_hexpand(true);
                last.set_halign(gtk::Align::End);
            }
            numbers.set_visible(numbers.first_child().is_some());
            self.content.append(&panel);
        }
        for tile in rest {
            let row = self.build_row(tile);
            self.content.append(&row);
        }
        self.clear_readouts();
    }

    /// The frame rate and frame times come first here too.
    fn build_strip(&mut self) {
        let strip = gtk::Box::new(Orientation::Horizontal, 20);
        let (mut tiles, rest): (Vec<_>, Vec<_>) = self.shown_tiles().into_iter().partition(leads);
        tiles.extend(rest);
        for tile in tiles {
            let frame = tile.metric == Metric::FrameTime;
            let entry = gtk::Box::new(Orientation::Horizontal, 8);
            entry.add_css_class("metric");
            entry.add_css_class(tile.metric.class());
            // The frame rate and times carry their own units.
            if !frame && tile.metric != Metric::Fps {
                entry.append(&hud_label(tile.metric.short_title(), "metric-name", 0.));
            }
            if !frame || tile.wants_field("avg") {
                let readout = Readout::in_strip(&entry);
                self.readouts.insert(tile.metric, readout);
            }
            if frame && tile.wants_field("graph") {
                let graph = chart(Rc::clone(&self.history), 18, false);
                graph.set_width_request(110);
                graph.set_valign(gtk::Align::Center);
                entry.append(&graph);
                self.graph = Some(graph);
            }
            if entry.first_child().is_some() {
                strip.append(&entry);
            }
        }
        self.content.append(&strip);
        self.clear_readouts();
    }

    fn build_row(&mut self, tile: &Tile) -> gtk::Box {
        let row = gtk::Box::new(Orientation::Horizontal, 0);
        row.add_css_class("metric");
        row.add_css_class(tile.metric.class());
        let name = hud_label(tile.metric.short_title(), "metric-name", 0.);
        name.set_width_request(readout::NAME);
        row.append(&name);
        let readout = Readout::in_row(&row, tile.metric, self.config.width);
        self.readouts.insert(tile.metric, readout);
        row
    }

    fn build_graph(&mut self, panel: &gtk::Box, tile: &Tile) {
        if !tile.wants_field("graph") {
            return;
        }
        let graph = chart(Rc::clone(&self.history), 30, false);
        let stack = gtk::Overlay::new();
        stack.set_child(Some(&graph));
        let waiting = hud_label(tr("等待影格資料"), "frame-waiting", 0.5);
        waiting.set_can_target(false);
        stack.add_overlay(&waiting);
        panel.append(&stack);
        self.graph = Some(graph);
        self.frame_waiting = Some(waiting);
    }

    fn build_captions(&mut self, panel: &gtk::Box, tile: &Tile) {
        let captions = gtk::Box::new(Orientation::Horizontal, 16);
        let scale = tile
            .wants_field("graph")
            .then(|| hud_label("", "frame-caption", 0.));
        let peak = (tile.wants_field("p95") || tile.wants_field("peak")).then(|| {
            let label = hud_label("", "frame-caption", 1.);
            label.set_hexpand(true);
            label
        });
        for label in scale.iter().chain(&peak) {
            captions.append(label);
        }
        if captions.first_child().is_some() {
            panel.append(&captions);
            self.frame_caption = Some((scale, peak));
        }
    }

    fn clear_readouts(&mut self) {
        for readout in self.readouts.values_mut() {
            readout.set("--");
        }
        if self.graph.is_none() {
            self.history.borrow_mut().clear();
        }
    }

    /// The standard and classic styles differ in the title, the typeface and the colours.
    fn build_table(&mut self) {
        let classic = self.config.style == Style::Classic;
        if classic {
            let header = gtk::Box::new(Orientation::Horizontal, 0);
            header.add_css_class("header");
            header.append(&hud_label("●  SYSTEM MONITOR", "header-title", 0.));
            let status = hud_label("LIVE  1s", "header-status", 1.);
            status.set_hexpand(true);
            header.append(&status);
            self.content.append(&header);
        }
        let grid = Grid::new();
        grid.set_column_spacing(match self.config.columns {
            1 => 0,
            _ if classic => 8,
            _ => 24,
        });
        grid.set_column_homogeneous(true);
        self.content.append(&grid);
        let columns = self.config.columns as i32;
        for (i, tile) in (0_i32..).zip(self.config.tiles.iter().filter(|tile| tile.enabled)) {
            let frame = tile.metric == Metric::FrameTime;
            let name = hud_label(
                if frame {
                    "FRAME TIME"
                } else {
                    tile.metric.title()
                },
                if frame { "frame-title" } else { "metric-name" },
                0.,
            );
            if !frame {
                name.add_css_class(if tile.metric == Metric::Fps {
                    "gpu"
                } else {
                    tile.metric.class()
                });
            }
            let value = hud_label(
                if tile.metric == Metric::Fps {
                    "-- / --"
                } else {
                    "--"
                },
                if frame { "frame-value" } else { "metric-value" },
                1.,
            );
            if columns > 1 {
                value.set_ellipsize(gtk::pango::EllipsizeMode::End);
            }
            let row = gtk::Box::new(Orientation::Horizontal, 0);
            row.append(&name);
            if !frame || tile.wants_field("avg") {
                value.set_hexpand(true);
                row.append(&value);
                let readout = if classic {
                    Readout::plain(value)
                } else {
                    Readout::rich(value)
                };
                self.readouts.insert(tile.metric, readout);
            }
            if frame {
                let show_graph = tile.wants_field("graph");
                let show_p95 = tile.wants_field("p95");
                let show_peak = tile.wants_field("peak");
                let panel = gtk::Box::new(Orientation::Vertical, 5);
                panel.add_css_class("frame-history");
                panel.append(&row);
                if show_graph {
                    let frame_overlay = gtk::Overlay::new();
                    let graph = chart(Rc::clone(&self.history), 35, classic);
                    frame_overlay.set_child(Some(&graph));
                    let waiting = hud_label("WAITING FOR FRAME DATA", "frame-waiting", 0.5);
                    frame_overlay.add_overlay(&waiting);
                    waiting.set_can_target(false);
                    panel.append(&frame_overlay);
                    self.graph = Some(graph);
                    self.frame_waiting = Some(waiting);
                } else {
                    self.history.borrow_mut().clear();
                }
                if show_graph || show_p95 || show_peak {
                    let captions = gtk::Box::new(Orientation::Horizontal, 0);
                    let scale = if show_graph {
                        let l = hud_label("30s   0–40 ms", "frame-caption", 0.);
                        captions.append(&l);
                        Some(l)
                    } else {
                        None
                    };
                    let peak = if show_p95 || show_peak {
                        let l = hud_label("PEAK  --", "frame-caption", 1.);
                        l.set_hexpand(true);
                        captions.append(&l);
                        Some(l)
                    } else {
                        None
                    };
                    panel.append(&captions);
                    self.frame_caption = Some((scale, peak));
                }
                grid.attach(&panel, i % columns, i / columns, 1, 1);
            } else {
                row.add_css_class("metric");
                row.add_css_class(tile.metric.class());
                grid.attach(&row, i % columns, i / columns, 1, 1);
            }
        }
    }

    fn sample(&mut self) {
        let shown = self.window.is_visible();
        let tiles = shown && wants_frames(&self.config);
        let recording = self.recorder.is_active() && !self.preview;
        // A recording reads the frame log and the capture whether or not any tile shows them.
        let frames = if tiles || recording {
            self.pid
                .and_then(|_| self.tail.sample(Path::new(&self.config.timing_path)))
        } else {
            None
        };
        let output_tile = shown
            && self.readouts.contains_key(&Metric::Fps)
            && self.config.wants_field(Metric::Fps, "output");
        let capture = if output_tile || recording {
            self.gnumon.sample(Path::new(&self.config.gnumon), self.pid)
        } else {
            self.gnumon.stop();
            None
        };
        if recording {
            self.record(frames, capture);
        }
        if !shown {
            return;
        }
        self.update_tiles(tiles, frames, capture.filter(|_| output_tile));
        // Readings requested by an earlier tick; they share this tick's redraw.
        let now = Instant::now();
        for (metric, value) in self.system.poll(now).into_iter().flatten() {
            if let Some(readout) = self.readouts.get_mut(&metric) {
                if self.config.style == Style::Strip {
                    readout.set(&readout::brief(metric, &value));
                } else {
                    readout.set(&value);
                }
            }
        }
        if self
            .last_system
            .is_none_or(|t| now.duration_since(t) >= Duration::from_millis(950))
            && self.system.request(self.pid, now)
        {
            self.last_system = Some(now);
        }
    }

    /// Offers this tick's observation to the recording. Preview is never recorded.
    fn record(&mut self, frames: Option<Frames>, capture: Option<f64>) {
        if self.preview {
            return;
        }
        self.recorder.frame_times(self.tail.new_frame_times());
        let sample = recording_sample(self.pid, frames, capture);
        if self.recorder.sample(&sample).is_err()
            && let Some(summary) = self.recorder.finish_async()
        {
            // The write failed: the partial file is kept and reported as the last recording.
            self.finished(summary);
        }
    }

    fn update_tiles(&mut self, wants_frames: bool, frames: Option<Frames>, capture: Option<f64>) {
        let table = self.config.style.has_columns();
        let classic = self.config.style == Style::Classic;
        if wants_frames {
            if let Some(readout) = self.readouts.get_mut(&Metric::Fps) {
                let want_native = self.config.wants_field(Metric::Fps, "native");
                let want_output = self.config.wants_field(Metric::Fps, "output");
                let left = frames
                    .map(|f| format!("{:.0}", f.render))
                    .unwrap_or_else(|| "--".into());
                let output = output_fps(frames, capture, want_native);
                let right = output
                    .map(|v| format!("{v:.0}"))
                    .unwrap_or_else(|| "--".into());
                // Large numbers and the strip have no name in front of them.
                let unit = match self.config.style {
                    Style::Bars | Style::Strip => " FPS",
                    _ => "",
                };
                let text = match (want_native, want_output) {
                    (true, true) if !table => trf("{0}{1}  輸出 {2}", &[&left, &unit, &right]),
                    (true, false) if !table => format!("{left}{unit}"),
                    (false, true) if !table => trf("輸出 {0}", &[&right]),
                    (true, true) => format!("{left} / {right}"),
                    (true, false) => left,
                    (false, true) => right,
                    (false, false) => "--".into(),
                };
                readout.set(&text);
                self.origin = status::Frames {
                    shown: true,
                    native: (want_native && frames.is_some()).then_some(Origin::Ngx),
                    output: if !want_output || output.is_none() {
                        None
                    } else if capture.is_some() {
                        Some(Origin::Gnumon)
                    } else {
                        frames
                            .and_then(|f| f.generated)
                            .map(|_| Origin::NgxEstimate)
                    },
                };
                if self.captured != Some(capture.is_some()) {
                    self.captured = Some(capture.is_some());
                    readout.label().set_tooltip_text(Some(if capture.is_some() {
                        "Native (NGX) / GNUMON captured FPS"
                    } else {
                        "Native / estimated output from logged generated frames"
                    }));
                }
            } else {
                self.origin = status::Frames::default();
            }
            if let Some(readout) = self.readouts.get_mut(&Metric::FrameStats) {
                let want_p50 = self.config.wants_field(Metric::FrameStats, "p50");
                let want_p95 = self.config.wants_field(Metric::FrameStats, "p95");
                let want_low = self.config.wants_field(Metric::FrameStats, "low");
                let text = frames.map_or_else(
                    || "--".into(),
                    |f| {
                        let mut parts = Vec::with_capacity(3);
                        if want_p50 {
                            let v = f
                                .p50_ms
                                .map_or("--".into(), |ms| format!("{:.0}", 1000. / ms));
                            parts.push(format!("P50 {v}"));
                        }
                        if want_p95 {
                            let v = f
                                .p95_ms
                                .map_or("--".into(), |ms| format!("{:.0}", 1000. / ms));
                            parts.push(format!("P95 {v}"));
                        }
                        if want_low {
                            let v = f
                                .low_1pct_fps
                                .map_or("--".into(), |fps| format!("{fps:.0}"));
                            parts.push(format!("LOW {v}"));
                        }
                        if parts.is_empty() {
                            "--".into()
                        } else {
                            parts.join("  ")
                        }
                    },
                );
                readout.set(&text);
            }
            if let Some(readout) = self.readouts.get_mut(&Metric::Dlss) {
                let want_sr = self.config.wants_field(Metric::Dlss, "sr");
                let want_fg = self.config.wants_field(Metric::Dlss, "fg");
                let want_res = self.config.wants_field(Metric::Dlss, "res");
                let text = frames.map_or_else(
                    || "--".into(),
                    |f| {
                        let mut parts = Vec::with_capacity(3);
                        if want_sr {
                            parts.push(f.sr_ms.map_or("SR --".into(), |v| format!("SR {v:.2}ms")));
                        }
                        if want_fg {
                            parts.push(match (f.fg_ms, f.fg_factor) {
                                (Some(ms), Some(n)) => format!("FG {ms:.2}ms x{n}"),
                                (Some(ms), None) => format!("FG {ms:.2}ms"),
                                (None, Some(n)) => format!("FG x{n}"),
                                (None, None) => "FG off".into(),
                            });
                        }
                        if want_res {
                            match (f.sr_res, f.out_res) {
                                (Some((sw, sh)), Some((ow, oh))) => {
                                    parts.push(format!("{sw}x{sh}→{ow}x{oh}"))
                                }
                                (Some((sw, sh)), None) => parts.push(format!("{sw}x{sh}")),
                                _ => {}
                            }
                        }
                        if parts.is_empty() {
                            "--".into()
                        } else {
                            parts.join("  ")
                        }
                    },
                );
                readout.set(&text);
            }
            if self.config.wants(Metric::FrameTime) {
                if let Some(readout) = self.readouts.get_mut(&Metric::FrameTime) {
                    let value = frames
                        .map(|f| format!("{:.2} ms", f.average_ms))
                        .unwrap_or_else(|| "--".into());
                    readout.set(&value);
                }
                let updated = if self.graph.is_some() {
                    let mut history = self.history.borrow_mut();
                    let updated = advance(&mut history, frames, Instant::now());
                    if let Some((Some(scale), _)) = &self.frame_caption {
                        let span = if table { "30s" } else { tr("30 秒") };
                        set(
                            scale,
                            &format!("{span}   0–{:.0} ms", chart_scale(&history, classic)),
                        );
                    }
                    updated
                } else {
                    false
                };
                if let Some(waiting) = &self.frame_waiting {
                    // Earlier frames stay readable through a freeze or a loading screen.
                    waiting.set_visible(frames.is_none() && self.history.borrow().is_empty());
                }
                if let Some((_, Some(peak))) = &self.frame_caption {
                    let want_p95 = self.config.wants_field(Metric::FrameTime, "p95");
                    let want_peak = self.config.wants_field(Metric::FrameTime, "peak");
                    let p95 = frames.and_then(|f| f.p95_ms);
                    let high = frames.and_then(|f| f.peak_ms);
                    let most = if table { "PEAK" } else { tr("最高") };
                    let caption = match (want_p95, want_peak, p95, high) {
                        (true, true, Some(p), Some(h)) => format!("P95 {p:.1}  {most} {h:.1} ms"),
                        (_, true, _, Some(h)) => format!("{most}  {h:.2} ms"),
                        (true, _, Some(p), _) => format!("P95  {p:.2} ms"),
                        (_, true, _, _) => format!("{most}  --"),
                        (true, _, _, _) => "P95  --".into(),
                        _ => String::new(),
                    };
                    set(peak, &caption);
                }
                if updated && let Some(graph) = &self.graph {
                    graph.queue_draw();
                }
            }
        } else {
            self.origin = status::Frames::default();
        }
    }
}

/// The output frame rate. With the native rate beside it, a capture that only repeats that rate is
/// left out: no frames are being generated. Frame generation at least doubles the rate.
fn output_fps(frames: Option<Frames>, capture: Option<f64>, beside_native: bool) -> Option<f64> {
    match (frames, capture) {
        (Some(f), Some(fps)) if beside_native && fps < f.render * 1.5 => None,
        (_, Some(fps)) => Some(fps),
        (f, None) => f.and_then(|f| f.generated),
    }
}

/// What the bars and the strip show before everything else.
fn leads(tile: &Tile) -> bool {
    matches!(tile.metric, Metric::Fps | Metric::FrameTime)
}

fn wants_frames(config: &Config) -> bool {
    [
        Metric::Fps,
        Metric::FrameTime,
        Metric::FrameStats,
        Metric::Dlss,
    ]
    .into_iter()
    .any(|m| config.wants(m))
}

/// One recording row's worth of observation. Output FPS is the GNUMON capture when there is one,
/// otherwise the estimate from logged generated frames, and says which; the frame-time cells are
/// the log's rolling window, used only when no raw frame times arrived in the interval.
fn recording_sample(pid: Option<u32>, frames: Option<Frames>, capture: Option<f64>) -> Sample {
    let (output_fps, output_source) = match (capture, frames.and_then(|f| f.generated)) {
        (Some(fps), _) => (Some(fps), Some(OutputSource::Gnumon)),
        (None, Some(fps)) => (Some(fps), Some(OutputSource::NgxEstimate)),
        (None, None) => (None, None),
    };
    Sample {
        pid,
        native_fps: frames.map(|f| f.render),
        output_fps,
        output_source,
        reported_mean_ms: frames.map(|f| f.average_ms),
        reported_p95_ms: frames.and_then(|f| f.p95_ms),
        reported_peak_ms: frames.and_then(|f| f.peak_ms),
        preview: false,
    }
}

/// The profile for a game, applied to `base`: its name, which key matched (a Steam app ID wins
/// over the executable), and the resulting settings.
fn resolve_profile(
    store: &ProfileStore,
    base: &Config,
    steam_app_id: u32,
    exe: &str,
) -> Option<(String, &'static str, Config)> {
    let profile = store.find_match(steam_app_id, exe)?;
    let by = if steam_app_id != 0 && profile.steam_app_id == steam_app_id {
        "steam_app_id"
    } else {
        "executable"
    };
    let config = profile.apply_to(base);
    Some((profile.name, by, config))
}

fn hud_label(text: &str, class: &str, align: f32) -> Label {
    let label = Label::new(Some(text));
    label.set_xalign(align);
    label.add_css_class(class);
    label
}

/// Adds this tick to the graph and says whether it needs drawing. Missing data leaves a gap instead
/// of erasing the frames that led to it; they scroll out after `SPAN`.
fn advance(history: &mut Points, frames: Option<Frames>, now: Instant) -> bool {
    let mut updated = false;
    match frames {
        Some(f) => {
            if let Some(peak) = f.batch_peak_ms {
                history.push_back((now, f.average_ms, peak));
                updated = true;
            }
        }
        None if !history.is_empty() => {
            if history.back().is_some_and(|s| !s.2.is_nan()) {
                history.push_back((now, f64::NAN, f64::NAN));
            }
            updated = true;
        }
        None => (),
    }
    while history
        .front()
        .is_some_and(|s| now.saturating_duration_since(s.0) > SPAN || s.2.is_nan())
    {
        history.pop_front();
    }
    updated
}

/// The top of the graph in ms. The classic one never shows less than 40 ms; the others follow the
/// frame times closely enough that a fast game does not leave the graph empty.
fn chart_scale(history: &Points, classic: bool) -> f64 {
    let peak = history.iter().map(|s| s.2).fold(0_f64, f64::max);
    if classic {
        (peak * 1.1 / 10.).ceil().max(4.) * 10.
    } else {
        let mut usual: Vec<f64> = history
            .iter()
            .map(|s| s.1)
            .filter(|v| !v.is_nan())
            .collect();
        usual.sort_by(f64::total_cmp);
        let usual = usual.get(usual.len() / 2).copied().unwrap_or(0.);
        // One long stall would flatten everything else for 30 seconds, so it runs off the top.
        ((peak * 1.2).min(usual * 4.) / 5.).ceil().max(3.) * 5.
    }
}

fn set(label: &Label, value: &str) {
    if label.text().as_str() != value {
        label.set_text(value);
    }
}

fn chart(history: History, height: i32, classic: bool) -> DrawingArea {
    let graph = DrawingArea::new();
    graph.set_height_request(height);
    graph.add_css_class("chart");
    graph.add_css_class("frame-grid");
    graph.set_tooltip_text(Some(
        "Last 30 seconds. Bright: sampled spikes. Dim: rolling average. Gaps: no frame data. Measured at NGX Evaluate.",
    ));
    graph.set_draw_func(move |area, cr, width, height| {
        let (w, h) = (f64::from(width), f64::from(height));
        let foreground = area.color();
        let color = |alpha: f64| {
            cr.set_source_rgba(
                f64::from(foreground.red()),
                f64::from(foreground.green()),
                f64::from(foreground.blue()),
                alpha * f64::from(foreground.alpha()),
            )
        };
        // GTK 4 paints the widget's CSS background and border itself, before this callback.
        let history = history.borrow();
        let max = chart_scale(&history, classic);
        cr.set_line_join(gtk::cairo::LineJoin::Round);
        if !classic {
            // A filled area reads as a level, where a lone line near the bottom looks like a border.
            let fade = gtk::cairo::LinearGradient::new(0., 0., 0., h);
            for (offset, alpha) in [(0., 0.45), (1., 0.06)] {
                fade.add_color_stop_rgba(
                    offset,
                    f64::from(foreground.red()),
                    f64::from(foreground.green()),
                    f64::from(foreground.blue()),
                    alpha * f64::from(foreground.alpha()),
                );
            }
            let mut last = None;
            for &(time, _, high) in history.iter() {
                if high.is_nan() {
                    if let Some(x) = last.take() {
                        cr.line_to(x, h);
                        cr.close_path();
                    }
                    continue;
                }
                let x = w * (1. - time.elapsed().as_secs_f64() / SPAN.as_secs_f64());
                if last.replace(x).is_none() {
                    cr.move_to(x, h);
                }
                cr.line_to(x, h * (1. - (high / max).min(1.)));
            }
            if let Some(x) = last {
                cr.line_to(x, h);
                cr.close_path();
            }
            if cr.set_source(&fade).is_ok() {
                let _ = cr.fill();
            }
        }
        for (peak, alpha) in [(false, 0.32), (true, 1.)] {
            // The fill already carries the average's weight.
            if !classic && !peak {
                continue;
            }
            color(alpha);
            cr.set_line_width(if !peak {
                1.
            } else if classic {
                1.8
            } else {
                1.5
            });
            let mut pen_down = false;
            for &(time, average, high) in history.iter() {
                if high.is_nan() {
                    pen_down = false;
                    continue;
                }
                let x = w * (1. - time.elapsed().as_secs_f64() / SPAN.as_secs_f64());
                let y = h * (1. - (if peak { high } else { average } / max).min(1.));
                if std::mem::replace(&mut pen_down, true) {
                    cr.line_to(x, y);
                } else {
                    cr.move_to(x, y);
                }
            }
            let _ = cr.stroke();
        }
    });
    graph
}

/// Effective hover hiding: the saved preference applies whenever the HUD is shown for real,
/// tracked game or not. Preview never hides, and never changes the preference itself.
fn hover_allowed(visible: bool, preview: bool, preference: bool) -> bool {
    visible && !preview && preference
}

#[cfg(test)]
mod tests {
    use super::{
        Layout, Points, SPAN, advance, chart_scale, hover_allowed, output_fps, recording_sample,
        resolve_profile,
    };
    use crate::{
        config::{Config, Style},
        frames::Frames,
        profiles::ProfileStore,
        recording::OutputSource,
    };
    use std::time::{Duration, Instant};

    #[test]
    fn only_layout_changes_rebuild_the_body() {
        let base = Config::parse(br#"{"timing_path":""}"#).unwrap();
        let same = |edit: fn(&mut Config)| {
            let mut next = base.clone();
            edit(&mut next);
            Layout::of(&base) == Layout::of(&next)
        };
        // Preview toggles hover hiding and the sources; neither touches widgets or geometry.
        assert!(same(|c| c.hover_hide = !c.hover_hide));
        assert!(same(|c| c.overlay = !c.overlay));
        assert!(same(|c| c.target = "Other.exe".into()));
        assert!(!same(|c| c.tiles[0].enabled = !c.tiles[0].enabled));
        assert!(!same(|c| c.tiles[0].fields[0].enabled = false));
        assert!(!same(|c| c.tiles.swap(0, 1)));
        assert!(!same(|c| c.corner = 3));
        assert!(!same(|c| c.x += 1));
        assert!(!same(|c| c.width += 1));
        assert!(!same(|c| c.columns = 2));
        assert!(!same(|c| c.style = Style::Strip));
        assert!(!same(|c| c.css = ".hud { padding: 0; }".into()));
    }

    #[test]
    fn recording_rows_name_their_output_source_and_never_claim_preview() {
        let frames = Frames {
            render: 60.,
            generated: Some(120.),
            average_ms: 16.6,
            peak_ms: Some(30.),
            p95_ms: Some(20.),
            ..Frames::default()
        };
        let estimate = recording_sample(Some(7), Some(frames), None);
        assert_eq!(estimate.output_source, Some(OutputSource::NgxEstimate));
        assert_eq!(estimate.output_fps, Some(120.));
        assert_eq!(estimate.native_fps, Some(60.));
        assert_eq!(estimate.reported_p95_ms, Some(20.));
        assert!(!estimate.preview && estimate.pid == Some(7));
        let captured = recording_sample(Some(7), Some(frames), Some(118.));
        assert_eq!(captured.output_source, Some(OutputSource::Gnumon));
        assert_eq!(captured.output_fps, Some(118.));
        // Without the frame log only the capture remains; with nothing there is no source at all.
        let capture_only = recording_sample(Some(7), None, Some(90.));
        assert_eq!(
            (capture_only.native_fps, capture_only.output_fps),
            (None, Some(90.))
        );
        let nothing = recording_sample(None, None, None);
        assert!(nothing.output_source.is_none() && nothing.reported_mean_ms.is_none());
    }

    #[test]
    fn steam_id_profile_wins_and_detection_stays_with_the_base() {
        let dir =
            std::env::temp_dir().join(format!("vitals-monitor-overlay-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = ProfileStore::open(dir.join("profiles.json")).unwrap();
        let mut layout = Config::parse(br#"{"timing_path":""}"#).unwrap();
        layout.width = 520;
        store
            .upsert_from_config("By exe", 0, "Game.exe", &layout)
            .unwrap();
        layout.width = 640;
        store
            .upsert_from_config("By app", 1234, "", &layout)
            .unwrap();

        let mut base = Config::parse(br#"{"timing_path":""}"#).unwrap();
        base.target = "Chosen.exe".into();
        base.auto_detect = true;
        base.overlay = true;
        base.gpu = "pci:0000:03:00.0".into();
        let (name, by, config) = resolve_profile(&store, &base, 1234, "game.EXE").unwrap();
        assert_eq!(
            (name.as_str(), by, config.width),
            ("By app", "steam_app_id", 640)
        );
        let (name, by, config) = resolve_profile(&store, &base, 0, "game.EXE").unwrap();
        assert_eq!(
            (name.as_str(), by, config.width),
            ("By exe", "executable", 520)
        );
        let (name, ..) = resolve_profile(&store, &base, 99, "game.exe").unwrap();
        assert_eq!(
            name, "By exe",
            "an unknown app ID falls back to the executable"
        );
        assert!(resolve_profile(&store, &base, 99, "other.exe").is_none());
        // Detection, enable flags and the GPU stay the user's global choice.
        assert_eq!(config.target, "Chosen.exe");
        assert!(config.auto_detect && config.overlay);
        assert_eq!(config.gpu, "pci:0000:03:00.0");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn output_is_only_shown_with_frame_generation() {
        let native = Frames {
            render: 120.,
            ..Frames::default()
        };
        let generating = Frames {
            generated: Some(240.),
            ..native
        };
        assert_eq!(output_fps(Some(native), None, true), None);
        assert_eq!(output_fps(Some(native), Some(121.), true), None);
        assert_eq!(output_fps(Some(native), Some(238.), true), Some(238.));
        assert_eq!(output_fps(Some(generating), None, true), Some(240.));
        // Without a native rate to compare with, the capture is all there is.
        assert_eq!(output_fps(None, Some(121.), true), Some(121.));
        assert_eq!(output_fps(Some(native), Some(121.), false), Some(121.));
    }

    #[test]
    fn the_graph_scale_follows_fast_games_except_in_the_classic_style() {
        let history: Points = [(Instant::now(), 8.3, 11.)].into();
        assert_eq!(chart_scale(&history, false), 15.);
        assert_eq!(chart_scale(&history, true), 40.);
        let slow: Points = [(Instant::now(), 20., 50.)].into();
        assert_eq!(chart_scale(&slow, false), 60.);
        let stall: Points = [8.3, 8.3, 90.]
            .map(|average| (Instant::now(), average, average * 2.5))
            .into();
        assert_eq!(chart_scale(&stall, false), 35.);
        assert_eq!(chart_scale(&Points::new(), false), 15.);
    }

    #[test]
    fn missing_frames_leave_one_gap_and_history_ages_out() {
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let frame = |peak| {
            Some(Frames {
                average_ms: 10.,
                batch_peak_ms: peak,
                ..Frames::default()
            })
        };
        let mut history = Points::new();
        assert!(!advance(&mut history, None, start), "nothing to draw yet");
        assert!(advance(&mut history, frame(Some(90.)), start));
        assert!(!advance(&mut history, frame(None), at(1)), "no new rows");
        // A freeze keeps the spike, adds a single gap and keeps scrolling.
        assert!(advance(&mut history, None, at(4)));
        assert!(advance(&mut history, None, at(5)));
        assert_eq!(history.len(), 2);
        assert_eq!(
            chart_scale(&history, true),
            100.,
            "a gap does not affect the scale"
        );
        assert!(advance(&mut history, frame(Some(12.)), at(6)));
        assert_eq!(history.len(), 3);
        // The gap goes with the last point before it.
        advance(
            &mut history,
            frame(None),
            start + SPAN + Duration::from_secs(1),
        );
        assert_eq!(history.len(), 1);
        assert!(advance(&mut history, None, at(60)), "one draw to erase it");
        assert!(history.is_empty());
        assert!(!advance(&mut history, None, at(61)));
    }

    #[test]
    fn hover_follows_preference_when_visible() {
        // visible, preview, preference
        assert!(hover_allowed(true, false, true), "normal or tracked game");
        assert!(!hover_allowed(true, false, false), "preference off");
        assert!(!hover_allowed(true, true, true), "preview");
        assert!(!hover_allowed(false, false, true), "hidden");
    }
}
