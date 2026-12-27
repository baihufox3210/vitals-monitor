use crate::{
    config::{Config, Metric, Tile},
    frames::{self, FrameTail, GameProbe},
    gnumon::{self, Gnumon},
    hover::Hover,
    status::{self, Detection, GnumonState, NgxState, Origin, Process, Source, Status},
    system::System,
};
use gtk::{
    Application, DrawingArea, Grid, Label, Orientation, Window,
    glib::{self, ControlFlow},
    prelude::*,
};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    path::Path,
    rc::Rc,
    time::{Duration, Instant},
};

type History = Rc<RefCell<VecDeque<(Instant, f64, f64)>>>;
const SPAN: Duration = Duration::from_secs(30);

/// Everything `rebuild` turns into widgets or surface geometry.
#[derive(PartialEq)]
struct Layout {
    tiles: Vec<Tile>,
    columns: u32,
    width: i32,
    x: i32,
    y: i32,
    corner: u32,
    // A stylesheet change can shrink the HUD, which needs the resize that `rebuild` requests.
    css: String,
}

impl Layout {
    fn of(config: &Config) -> Self {
        Self {
            tiles: config.tiles.clone(),
            columns: config.columns,
            width: config.width,
            x: config.x,
            y: config.y,
            corner: config.corner,
            css: config.css.clone(),
        }
    }
}

pub struct Overlay {
    window: Window,
    content: gtk::Box,
    labels: HashMap<Metric, Label>,
    graph: Option<DrawingArea>,
    frame_caption: Option<(Option<Label>, Option<Label>)>,
    frame_waiting: Option<Label>,
    history: History,
    tail: FrameTail,
    gnumon: Gnumon,
    probe: GameProbe,
    system: System,
    config: Config,
    pid: Option<u32>,
    last_system: Option<Instant>,
    preview: bool,
    sampler: Option<glib::SourceId>,
    hover: Rc<Hover>,
    captured: Option<bool>,
    built: Option<Layout>,
    /// Where the FPS tile's numbers came from at the last sample, for diagnostics.
    origin: status::Frames,
}

impl Overlay {
    pub fn new(app: &Application, config: Config) -> Result<Rc<RefCell<Self>>, &'static str> {
        // The protocol places this surface above fullscreen windows without taking keyboard focus.
        if !gtk4_layer_shell::is_supported() {
            return Err("The HUD needs a Wayland compositor with layer-shell support.");
        }
        let window = Window::new();
        window.set_application(Some(app));
        window.set_title(Some("Vitals Monitor overlay"));
        window.set_decorated(false);
        window.set_focusable(false);
        window.add_css_class("hud-surface");
        window.init_layer_shell();
        window.set_layer(Layer::Overlay);
        window.set_exclusive_zone(0);
        // The HUD never takes keyboard focus, whatever the compositor's default for layer surfaces.
        window.set_keyboard_mode(KeyboardMode::None);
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
        let overlay = Rc::new(RefCell::new(Self {
            window,
            content,
            labels: HashMap::new(),
            graph: None,
            frame_caption: None,
            frame_waiting: None,
            history: Rc::default(),
            tail: FrameTail::default(),
            gnumon: Gnumon::default(),
            probe: GameProbe::default(),
            system: System::default(),
            config,
            pid: None,
            last_system: None,
            preview: false,
            sampler: None,
            hover,
            captured: None,
            built: None,
            origin: status::Frames::default(),
        }));

        let weak = Rc::downgrade(&overlay);
        glib::timeout_add_local(Duration::from_secs(2), move || {
            let Some(overlay) = weak.upgrade() else {
                return ControlFlow::Break;
            };
            Self::refresh(&overlay);
            ControlFlow::Continue
        });
        Ok(overlay)
    }

    pub fn configure(this: &Rc<RefCell<Self>>, config: Config) {
        {
            let mut hud = this.borrow_mut();
            if hud.config.timing_path != config.timing_path || hud.config.target != config.target {
                hud.tail = FrameTail::default();
                hud.history.borrow_mut().clear();
                hud.pid = None;
            }
            if hud.config.gnumon != config.gnumon {
                hud.gnumon.stop();
            }
            hud.system.set_gpu(config.gpu_selection());
            let layout = Layout::of(&config);
            hud.config = config;
            hud.last_system = None;
            if hud.built.as_ref() != Some(&layout) {
                hud.rebuild();
                hud.built = Some(layout);
            }
        }
        Self::refresh(this);
    }

    pub fn set_preview(this: &Rc<RefCell<Self>>, enabled: bool, config: Config) {
        this.borrow_mut().preview = enabled;
        Self::configure(this, config);
    }

    /// A copy of what the HUD already knows, built when a diagnostics view asks. It reads no
    /// files and starts nothing; the only I/O is one small `/proc` read to name a detected game.
    pub fn status(&mut self) -> Status {
        let sampling = self.sampler.is_some();
        let active = self.config.overlay || self.preview;
        let auto = self.config.auto_detect;
        let name = match self.pid {
            Some(pid) if auto => self.probe.name(pid),
            _ if auto => None,
            _ => Some(self.config.target.clone()),
        };
        let detection = match (active, self.pid) {
            (false, _) => Detection::Inactive,
            (true, None) => Detection::Searching,
            (true, Some(_)) => Detection::Found,
        };
        let wants_frames = [
            Metric::Fps,
            Metric::FrameTime,
            Metric::FrameStats,
            Metric::Dlss,
        ]
        .into_iter()
        .any(|m| self.config.wants(m));
        let wants_output =
            self.config.wants(Metric::Fps) && self.config.wants_field(Metric::Fps, "output");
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
            },
            ngx,
            gnumon,
            frames: self.origin,
        }
    }

    fn refresh(this: &Rc<RefCell<Self>>) {
        let mut hud = this.borrow_mut();
        let pid = if hud.config.overlay || hud.preview {
            if hud.config.auto_detect {
                let blacklist: Vec<String> = hud
                    .config
                    .blacklist
                    .iter()
                    .filter(|e| e.enabled && !e.name.is_empty())
                    .map(|e| e.name.clone())
                    .collect();
                let blacklist_refs: Vec<&str> = blacklist.iter().map(|s| s.as_str()).collect();
                hud.probe.find_any(&blacklist_refs)
            } else {
                let target = hud.config.target.clone();
                hud.probe.find(&target)
            }
        } else {
            None
        };
        if hud.pid != pid {
            hud.pid = pid;
            hud.tail = FrameTail::default();
            hud.history.borrow_mut().clear();
            hud.gnumon.stop();
            hud.origin = status::Frames::default();
        }
        let visible =
            hud.preview || (hud.config.overlay && (!hud.config.auto_show || pid.is_some()));
        // Sets the input mode before the surface maps.
        let hover = hover_allowed(visible, hud.preview, hud.config.hover_hide);
        hud.hover.set_enabled(hover);
        if visible {
            hud.show(this);
        } else {
            hud.hide();
        }
    }

    /// Maps the surface and starts sampling. Hover hiding only changes opacity and input, so it
    /// never reaches this lifecycle.
    fn show(&mut self, this: &Rc<RefCell<Self>>) {
        if !self.window.is_visible() {
            self.window.present();
        }
        if self.sampler.is_none() {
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
    }

    /// Unmaps the surface and releases sampling resources, once per visible period.
    fn hide(&mut self) {
        if !self.window.is_visible() && self.sampler.is_none() {
            return;
        }
        self.window.set_visible(false);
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
        self.labels.clear();
        self.captured = None;
        self.graph = None;
        self.content.set_width_request(self.config.width);
        let right = self.config.corner % 2 == 1;
        let bottom = self.config.corner >= 2;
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
        let header = gtk::Box::new(Orientation::Horizontal, 0);
        header.add_css_class("header");
        header.append(&hud_label("●  SYSTEM MONITOR", "header-title", 0.));
        let status = hud_label("LIVE  1s", "header-status", 1.);
        status.set_hexpand(true);
        header.append(&status);
        self.content.append(&header);
        let grid = Grid::new();
        grid.set_column_spacing(if self.config.columns == 1 { 0 } else { 8 });
        grid.set_column_homogeneous(true);
        self.content.append(&grid);
        self.frame_caption = None;
        self.frame_waiting = None;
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
                self.labels.insert(tile.metric, value);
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
                    let graph = chart(Rc::clone(&self.history));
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
        self.window.set_default_size(1, 1);
        // The new body gets its region from the next layout pass, in the same commit as its
        // first buffer; whatever was known about the pointer belonged to the old one.
        self.hover.reset();
    }

    fn sample(&mut self) {
        let wants_frames = self.config.wants(Metric::Fps)
            || self.config.wants(Metric::FrameTime)
            || self.config.wants(Metric::FrameStats)
            || self.config.wants(Metric::Dlss);
        if wants_frames {
            let frames = self
                .pid
                .and_then(|_| self.tail.sample(Path::new(&self.config.timing_path)));
            if let Some(label) = self.labels.get(&Metric::Fps) {
                let want_native = self.config.wants_field(Metric::Fps, "native");
                let want_output = self.config.wants_field(Metric::Fps, "output");
                let capture = if want_output {
                    self.gnumon.sample(Path::new(&self.config.gnumon), self.pid)
                } else {
                    self.gnumon.stop();
                    None
                };
                let left = frames
                    .map(|f| format!("{:.0}", f.render))
                    .unwrap_or_else(|| "--".into());
                let right = capture
                    .or_else(|| frames.and_then(|f| f.generated))
                    .map(|v| format!("{v:.0}"))
                    .unwrap_or_else(|| "--".into());
                let text = match (want_native, want_output) {
                    (true, true) => format!("{left} / {right}"),
                    (true, false) => left,
                    (false, true) => right,
                    (false, false) => "--".into(),
                };
                set(label, &text);
                self.origin = status::Frames {
                    shown: true,
                    native: (want_native && frames.is_some()).then_some(Origin::Ngx),
                    output: if !want_output {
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
                    label.set_tooltip_text(Some(if capture.is_some() {
                        "Native (NGX) / GNUMON captured FPS"
                    } else {
                        "Native / estimated output from logged generated frames"
                    }));
                }
            } else {
                self.gnumon.stop();
                self.origin = status::Frames::default();
            }
            if let Some(label) = self.labels.get(&Metric::FrameStats) {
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
                set(label, &text);
            }
            if let Some(label) = self.labels.get(&Metric::Dlss) {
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
                set(label, &text);
            }
            if self.config.wants(Metric::FrameTime) {
                if let Some(label) = self.labels.get(&Metric::FrameTime) {
                    let value = frames
                        .map(|f| format!("{:.2} ms", f.average_ms))
                        .unwrap_or_else(|| "--".into());
                    set(label, &value);
                }
                let updated = if self.graph.is_some() {
                    let mut history = self.history.borrow_mut();
                    let updated = if let Some((peak, avg)) =
                        frames.and_then(|f| f.batch_peak_ms.map(|p| (p, f.average_ms)))
                    {
                        history.push_back((Instant::now(), avg, peak));
                        true
                    } else if frames.is_none() && !history.is_empty() {
                        history.clear();
                        true
                    } else {
                        false
                    };
                    while history.front().is_some_and(|s| s.0.elapsed() > SPAN) {
                        history.pop_front();
                    }
                    if let Some((Some(scale), _)) = &self.frame_caption {
                        set(scale, &format!("30s   0–{:.0} ms", chart_scale(&history)));
                    }
                    updated
                } else {
                    false
                };
                if let Some(waiting) = &self.frame_waiting {
                    waiting.set_visible(frames.is_none());
                }
                if let Some((_, Some(peak))) = &self.frame_caption {
                    let want_p95 = self.config.wants_field(Metric::FrameTime, "p95");
                    let want_peak = self.config.wants_field(Metric::FrameTime, "peak");
                    let caption = match frames {
                        None => match (want_p95, want_peak) {
                            (true, false) => "P95  --".into(),
                            (false, true) | (true, true) => "PEAK  --".into(),
                            (false, false) => String::new(),
                        },
                        Some(f) => match (want_p95, want_peak, f.p95_ms) {
                            (true, true, Some(p95)) => {
                                format!("P95 {:.1}  PEAK {:.1} ms", p95, f.peak_ms)
                            }
                            (true, true, None) | (false, true, _) => {
                                format!("PEAK  {:.2} ms", f.peak_ms)
                            }
                            (true, false, Some(p95)) => format!("P95  {p95:.2} ms"),
                            (true, false, None) => "P95  --".into(),
                            (false, false, _) => String::new(),
                        },
                    };
                    set(peak, &caption);
                }
                if updated && let Some(graph) = &self.graph {
                    graph.queue_draw();
                }
            }
        } else {
            self.gnumon.stop();
            self.origin = status::Frames::default();
        }
        if self
            .last_system
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(950))
        {
            self.last_system = Some(Instant::now());
            self.system.sample(&self.config, self.pid, |metric, value| {
                if let Some(label) = self.labels.get(&metric) {
                    set(label, &value);
                }
            });
        }
    }
}

fn hud_label(text: &str, class: &str, align: f32) -> Label {
    let label = Label::new(Some(text));
    label.set_xalign(align);
    label.add_css_class(class);
    label
}

fn chart_scale(history: &VecDeque<(Instant, f64, f64)>) -> f64 {
    let peak = history.iter().map(|s| s.2).fold(0_f64, f64::max);
    (peak * 1.1 / 10.).ceil().max(4.) * 10.
}

fn set(label: &Label, value: &str) {
    if label.text().as_str() != value {
        label.set_text(value);
    }
}

fn chart(history: History) -> DrawingArea {
    let graph = DrawingArea::new();
    graph.set_height_request(35);
    graph.add_css_class("chart");
    graph.add_css_class("frame-grid");
    graph.set_tooltip_text(Some(
        "Last 30 seconds. Bright: sampled spikes. Dim: rolling average. Measured at NGX Evaluate.",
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
        let max = chart_scale(&history);
        for (peak, alpha) in [(false, 0.32), (true, 1.)] {
            color(alpha);
            cr.set_line_width(if peak { 1.8 } else { 1. });
            for (i, &(time, average, high)) in history.iter().enumerate() {
                let x = w * (1. - time.elapsed().as_secs_f64() / SPAN.as_secs_f64());
                let y = h * (1. - if peak { high } else { average } / max);
                if i == 0 {
                    cr.move_to(x, y);
                } else {
                    cr.line_to(x, y);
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
    use super::{Layout, hover_allowed};
    use crate::config::Config;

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
        assert!(!same(|c| c.css = ".hud { padding: 0; }".into()));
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
