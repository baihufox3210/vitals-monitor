//! What the settings window edits, and its link to the HUD service.
//!
//! The window never draws a HUD. It edits a draft and sends the differences through the same
//! `--control` requests as the DMS dashboard, so both can be open and see one HUD.

use crate::i18n::{tr, trf};
use crate::{
    config::{Config, Metric, Patch},
    service,
};
use gtk::{gio, glib};
use serde::Deserialize;
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    ffi::{OsStr, OsString},
    process::{Command, Stdio},
    rc::Rc,
};

/// The parts of a `--control status` reply that the pages show.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct Report {
    pub process: Option<Process>,
    pub rows: Vec<Row>,
    pub recording: Recording,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Process {
    pub detection: String,
    pub name: Option<String>,
    pub steam_app_id: Option<u32>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Row {
    pub id: String,
    pub text: String,
    pub level: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Recording {
    pub active: bool,
    pub saving: bool,
    pub current: Option<Current>,
    pub last: Option<Last>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Current {
    pub game: Option<String>,
    pub elapsed_ms: u64,
    pub samples: u64,
    pub truncated: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Last {
    pub game: Option<String>,
    pub duration_ms: u64,
    pub samples: u64,
    pub truncated: bool,
    pub csv_path: String,
    pub error: Option<String>,
    pub summary_error: Option<String>,
    pub native_fps: Stat,
    pub output_fps: Stat,
    pub frame_time: FrameTime,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Stat {
    pub mean_of_samples: Option<f64>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct FrameTime {
    pub p95_ms_approx: Option<f64>,
}

impl Report {
    pub fn row(&self, id: &str) -> Option<&Row> {
        self.rows.iter().find(|row| row.id == id)
    }

    /// The tracked game, once there is one.
    pub fn game(&self) -> Option<(&str, u32)> {
        let process = self.process.as_ref().filter(|p| p.detection == "found")?;
        let name = process.name.as_deref().filter(|name| !name.is_empty())?;
        Some((name, process.steam_app_id.unwrap_or(0)))
    }
}

/// Runs a program and returns its stdout, or what it says went wrong.
pub async fn run(argv: &[&OsStr]) -> Result<String, String> {
    let flags = gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_PIPE;
    let process = gio::Subprocess::newv(argv, flags).map_err(|e| e.message().to_owned())?;
    let (out, err) = process
        .communicate_utf8_future(None)
        .await
        .map_err(|e| e.message().to_owned())?;
    if process.is_successful() {
        return Ok(out.map(Into::into).unwrap_or_default());
    }
    let err = err.as_deref().unwrap_or("").trim();
    Err(if err.is_empty() {
        tr("指令執行失敗。").into()
    } else {
        err.into()
    })
}

type Watcher = Box<dyn Fn(&Rc<Session>)>;

pub struct Session {
    /// Resolved once: an upgrade replaces the file, and the new one then speaks for this path.
    executable: OsString,
    /// The settings on disk when last read, which the draft is compared against.
    saved: RefCell<Config>,
    draft: RefCell<Config>,
    dirty: Cell<bool>,
    busy: Cell<bool>,
    previewing: Cell<bool>,
    /// Identifies this window's preview to the service, so a late stop never closes another one.
    token: RefCell<Option<String>>,
    /// The outcome of the last request, and whether it failed.
    notice: RefCell<Option<(String, bool)>>,
    /// Whether the HUD service is on the bus; `None` until the bus has answered.
    running: Cell<Option<bool>>,
    /// The latest status, or why there is none.
    report: RefCell<Result<Report, String>>,
    polling: Cell<bool>,
    /// Raised by a recording request, which makes a poll already under way out of date.
    epoch: Cell<u32>,
    pub recording_busy: Cell<bool>,
    pub recording_notice: RefCell<String>,
    /// Which metrics show their details. Kept here so that reloading the pages keeps it.
    pub expanded: RefCell<HashSet<Metric>>,
    /// The page being shown, kept for when the window is built again.
    pub page: RefCell<String>,
    window_watchers: RefCell<Vec<Watcher>>,
    page_watchers: RefCell<Vec<Watcher>>,
    rebuild: RefCell<Option<Watcher>>,
}

impl Session {
    pub fn new(config: Config) -> Rc<Self> {
        let session = Rc::new(Self {
            executable: std::env::current_exe()
                .map_or_else(|_| "vitals-monitor".into(), OsString::from),
            saved: RefCell::new(config.clone()),
            draft: RefCell::new(config),
            dirty: Cell::new(false),
            busy: Cell::new(false),
            previewing: Cell::new(false),
            token: RefCell::default(),
            notice: RefCell::default(),
            running: Cell::new(None),
            report: RefCell::new(Ok(Report::default())),
            polling: Cell::new(false),
            epoch: Cell::new(0),
            recording_busy: Cell::new(false),
            recording_notice: RefCell::default(),
            expanded: RefCell::default(),
            page: RefCell::default(),
            window_watchers: RefCell::default(),
            page_watchers: RefCell::default(),
            rebuild: RefCell::default(),
        });
        let (appeared, vanished) = (Rc::downgrade(&session), Rc::downgrade(&session));
        gio::bus_watch_name(
            gio::BusType::Session,
            service::BUS_NAME,
            gio::BusNameWatcherFlags::NONE,
            move |_, _, _| {
                if let Some(session) = appeared.upgrade() {
                    session.running.set(Some(true));
                    session.notify();
                    session.poll();
                }
            },
            move |_, _| {
                if let Some(session) = vanished.upgrade() {
                    // The preview and any recording ended with the process.
                    session.running.set(Some(false));
                    session.previewing.set(false);
                    session.notice.take();
                    *session.report.borrow_mut() = Ok(Report::default());
                    session.notify();
                }
            },
        );
        session
    }

    pub fn draft(&self) -> Config {
        self.draft.borrow().clone()
    }

    pub fn dirty(&self) -> bool {
        self.dirty.get()
    }

    pub fn busy(&self) -> bool {
        self.busy.get()
    }

    pub fn previewing(&self) -> bool {
        self.previewing.get()
    }

    pub fn running(&self) -> Option<bool> {
        self.running.get()
    }

    /// The HUD is switched on, but nothing is running that could show it.
    pub fn stopped(&self) -> bool {
        self.saved.borrow().overlay && self.running.get() == Some(false)
    }

    pub fn notice(&self) -> Option<(String, bool)> {
        self.notice.borrow().clone()
    }

    pub fn report(&self) -> Result<Report, String> {
        self.report.borrow().clone()
    }

    pub fn saved_language(&self) -> String {
        self.saved.borrow().language.clone()
    }

    /// Forgets the widgets of a window that is about to be built again.
    pub fn unwatch(&self) {
        self.window_watchers.borrow_mut().clear();
        self.page_watchers.borrow_mut().clear();
        self.rebuild.borrow_mut().take();
    }

    /// Calls `watcher` now and after every change, for as long as the window exists.
    pub fn watch(self: &Rc<Self>, watcher: impl Fn(&Rc<Self>) + 'static) {
        watcher(self);
        self.window_watchers.borrow_mut().push(Box::new(watcher));
    }

    /// Like [`Self::watch`], until the pages are built again.
    pub fn watch_page(self: &Rc<Self>, watcher: impl Fn(&Rc<Self>) + 'static) {
        watcher(self);
        self.page_watchers.borrow_mut().push(Box::new(watcher));
    }

    /// Sets how the pages are built from the draft, and builds them.
    pub fn build_pages(self: &Rc<Self>, build: impl Fn(&Rc<Self>) + 'static) {
        build(self);
        *self.rebuild.borrow_mut() = Some(Box::new(build));
    }

    pub fn notify(self: &Rc<Self>) {
        for watchers in [&self.window_watchers, &self.page_watchers] {
            for watcher in watchers.borrow().iter() {
                watcher(self);
            }
        }
    }

    pub fn edit(self: &Rc<Self>, change: impl FnOnce(&mut Config)) {
        change(&mut self.draft.borrow_mut());
        self.notice.take();
        self.compare();
        self.notify();
    }

    fn compare(&self) {
        let changes = self.saved.borrow().changes(&self.draft.borrow());
        self.dirty.set(!changes.is_empty());
    }

    /// Takes the settings now on disk as the saved ones. Edits made since `sent` stay in the
    /// draft; `None` discards the whole draft.
    fn reload(self: &Rc<Self>, sent: Option<&Config>) -> std::io::Result<()> {
        let saved = Config::load()?;
        let edits = sent.map_or_else(Patch::new, |sent| sent.changes(&self.draft.borrow()));
        // A reorder can conflict with another editor's; the saved layout then wins.
        let draft = Config::preview(&edits).unwrap_or_else(|_| saved.clone());
        let same = self.draft.borrow().changes(&draft).is_empty();
        *self.saved.borrow_mut() = saved;
        *self.draft.borrow_mut() = draft;
        self.compare();
        if !same {
            self.page_watchers.borrow_mut().clear();
            if let Some(build) = &*self.rebuild.borrow() {
                build(self);
            }
        }
        Ok(())
    }

    pub fn discard(self: &Rc<Self>) {
        let notice = self
            .reload(None)
            .err()
            .map(|e| (trf("無法讀取設定：{0}", &[&e]), true));
        *self.notice.borrow_mut() = notice;
        self.notify();
    }

    async fn control(&self, args: &[&str]) -> Result<String, String> {
        let mut argv = vec![self.executable.as_os_str(), OsStr::new("--control")];
        argv.extend(args.iter().map(OsStr::new));
        run(&argv).await
    }

    /// Saves the draft and shows it. Also starts the service if it is not running.
    pub fn apply(self: &Rc<Self>) {
        self.request(|session| async move {
            let sent = session.draft();
            let patch = serde_json::Value::Object(session.saved.borrow().changes(&sent));
            session.control(&["apply", &patch.to_string()]).await?;
            // Applying ends any preview.
            session.previewing.set(false);
            session.token.take();
            session
                .reload(Some(&sent))
                .map_err(|e| trf("已套用，但無法重新讀取設定：{0}", &[&e]))?;
            // A newly chosen language applies to this message too.
            crate::i18n::set(&session.saved_language());
            Ok(tr("已套用").into())
        });
    }

    /// Shows the draft without saving it.
    pub fn preview(self: &Rc<Self>) {
        self.request(|session| async move {
            let patch =
                serde_json::Value::Object(session.saved.borrow().changes(&session.draft.borrow()));
            let token = session
                .token
                .borrow_mut()
                .get_or_insert_with(|| glib::uuid_string_random().into())
                .clone();
            let result = session
                .control(&["preview", &patch.to_string(), &token])
                .await;
            if result.is_err() && !session.previewing.get() {
                // Nothing is showing under this token, so the next attempt gets its own.
                session.token.take();
            }
            result?;
            session.previewing.set(true);
            Ok(String::new())
        });
    }

    pub fn stop_preview(self: &Rc<Self>) {
        self.request(|session| async move {
            let token = session.token.borrow().clone().unwrap_or_default();
            session.control(&["stop-preview", &token]).await?;
            session.previewing.set(false);
            session.token.take();
            Ok(String::new())
        });
    }

    fn request<F: Future<Output = Result<String, String>> + 'static>(
        self: &Rc<Self>,
        work: impl FnOnce(Rc<Self>) -> F + 'static,
    ) {
        if self.busy.replace(true) {
            return;
        }
        self.notice.take();
        self.notify();
        let session = Rc::clone(self);
        glib::spawn_future_local(async move {
            let notice = match work(Rc::clone(&session)).await {
                Ok(text) => Some((text, false)).filter(|(text, _)| !text.is_empty()),
                Err(error) => Some((error, true)),
            };
            session.busy.set(false);
            *session.notice.borrow_mut() = notice;
            session.notify();
            session.poll();
        });
    }

    /// Closes this window's preview without waiting, for when the window goes away. A preview
    /// request that is still under way is refused by the service because of the token.
    pub fn abandon_preview(&self) {
        if let Some(token) = self.token.take() {
            let _ = Command::new(&self.executable)
                .args(["--control", "stop-preview", &token])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
    }

    /// Reads the HUD's status once. Does nothing while the service is down.
    pub fn poll(self: &Rc<Self>) {
        if self.running.get() != Some(true) || self.recording_busy.get() || self.polling.get() {
            return;
        }
        self.polling.set(true);
        let (session, epoch) = (Rc::clone(self), self.epoch.get());
        glib::spawn_future_local(async move {
            let reply = session.control(&["status"]).await;
            session.polling.set(false);
            if session.epoch.get() != epoch || session.running.get() != Some(true) {
                return;
            }
            *session.report.borrow_mut() = reply
                .and_then(|text| serde_json::from_str(&text).map_err(|e| e.to_string()))
                .map_err(|e| trf("無法取得面板狀態：{0}", &[&e]));
            session.notify();
        });
    }

    /// `record-start` or `record-stop`.
    pub fn record(self: &Rc<Self>, operation: &'static str) {
        if self.recording_busy.replace(true) {
            return;
        }
        self.epoch.set(self.epoch.get().wrapping_add(1));
        self.recording_notice.take();
        self.notify();
        let session = Rc::clone(self);
        glib::spawn_future_local(async move {
            let reply = session.control(&[operation]).await.and_then(|text| {
                serde_json::from_str::<Recording>(&text)
                    .map_err(|e| trf("無法確認錄製狀態：{0}", &[&e]))
            });
            session.recording_busy.set(false);
            match reply {
                Ok(recording) => {
                    let mut report = session.report.borrow_mut();
                    let mut next = report.clone().unwrap_or_default();
                    next.recording = recording;
                    *report = Ok(next);
                }
                Err(error) => *session.recording_notice.borrow_mut() = error,
            }
            session.notify();
            session.poll();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::Report;

    #[test]
    fn reads_what_the_service_prints() {
        // The service's own types, so a field renamed there fails here.
        let live = serde_json::json!({
            "version": crate::status::VERSION,
            "process": crate::status::Process {
                detection: crate::status::Detection::Found,
                mode: "auto",
                name: Some("game.exe".into()),
                pid: Some(7),
                steam_app_id: None,
            },
            "rows": [crate::status::Row {
                id: "gnumon",
                label: "GNUMON",
                text: "x".into(),
                level: crate::status::Level::Warn,
            }],
            "recording": crate::status::RecordingReport::default(),
        });
        let report: Report = serde_json::from_value(live).unwrap();
        assert_eq!(report.game(), Some(("game.exe", 0)));
        assert_eq!(report.row("gnumon").unwrap().level, "warn");
        assert!(!report.recording.active);

        let stopped = r#"{"version":1,"service":"stopped","rows":[]}"#;
        let report: Report = serde_json::from_str(stopped).unwrap();
        assert!(report.game().is_none() && report.recording.last.is_none());
    }
}
