use crate::{
    config::{Config, Patch},
    overlay::Overlay,
    status::RecordingReport,
};
use gtk::{
    Application, CssParserError, CssProvider, gdk, gio,
    glib::{self, translate::ToGlibPtr},
    prelude::*,
};
use std::{cell::RefCell, collections::VecDeque, ffi::CString, process::Command, rc::Rc};

type Hud = Rc<RefCell<Overlay>>;

/// Stopped tokens remembered so a request that was overtaken by its own stop stays dead.
const CANCELLED_TOKENS: usize = 64;
const TOKEN_LIMIT: usize = 128;

/// Who owns the current preview. A Dash session passes an opaque token that it keeps for every
/// update of one preview and replaces after a stop or close. Clients without a token keep the old
/// behaviour: their preview is anonymous and their stop closes any preview.
///
/// Each control call is a separate process, so a stop sent while the page closes can reach the
/// service before the preview request that was already in flight. A token stop therefore also
/// cancels its token: a later preview carrying it is refused instead of mapping a stale HUD. A
/// stop whose token does not own the preview (an older session's cancellation) changes nothing.
#[derive(Default)]
struct Previews {
    /// `None`: no preview. `Some(None)`: an anonymous preview.
    owner: Option<Option<String>>,
    cancelled: VecDeque<String>,
}

impl Previews {
    #[cfg(test)]
    fn active(&self) -> bool {
        self.owner.is_some()
    }

    /// Checks a preview request before anything changes.
    fn admit(&self, token: Option<&str>) -> Result<(), String> {
        match token {
            Some(t) if self.cancelled.iter().any(|c| c == t) => {
                Err("此預覽已關閉，忽略逾時的預覽要求".into())
            }
            _ => Ok(()),
        }
    }

    fn begin(&mut self, token: Option<&str>) {
        self.owner = Some(token.map(str::to_owned));
    }

    fn applied(&mut self) {
        self.owner = None;
    }

    /// Returns whether the preview ended and the applied settings must be restored.
    fn stop(&mut self, token: Option<&str>) -> bool {
        let Some(token) = token else {
            return self.owner.take().is_some();
        };
        if !self.cancelled.iter().any(|c| c == token) {
            if self.cancelled.len() == CANCELLED_TOKENS {
                self.cancelled.pop_front();
            }
            self.cancelled.push_back(token.to_owned());
        }
        if self
            .owner
            .as_ref()
            .is_some_and(|o| o.as_deref() == Some(token))
        {
            self.owner = None;
            true
        } else {
            false
        }
    }
}

/// An empty argument means no token, so callers may always pass the position.
fn token(arg: Option<&str>) -> Result<Option<&str>, String> {
    match arg.filter(|t| !t.is_empty()) {
        Some(t) if t.len() > TOKEN_LIMIT || t.chars().any(char::is_control) => {
            Err("預覽識別碼無效".into())
        }
        other => Ok(other),
    }
}

struct Session {
    hud: Hud,
    applied: Config,
    /// The custom provider and the text it was built from.
    style: Option<(CssProvider, String)>,
    display: gdk::Display,
    previews: Previews,
    /// Keeps the service alive while the HUD window is unmapped.
    _hold: gio::ApplicationHoldGuard,
}

impl Session {
    fn new(app: &Application) -> Result<Self, String> {
        let display = gdk::Display::default().ok_or("無法連線到 Wayland 桌面")?;
        let base = provider(include_str!("theme.css"))?;
        gtk::style_context_add_provider_for_display(&display, &base, 600);
        let applied = Config::load().map_err(|e| e.to_string())?;
        let hud = Overlay::new(app, applied.clone()).map_err(str::to_string)?;
        let mut session = Self {
            hud,
            applied,
            style: None,
            display,
            previews: Previews::default(),
            _hold: app.hold(),
        };
        if let Ok(css) = provider(&session.applied.css) {
            session.set_style(css, &session.applied.css.clone());
        }
        Overlay::configure(&session.hud, session.applied.clone());
        Ok(session)
    }
    fn set_style(&mut self, provider: CssProvider, text: &str) {
        // Swapping in an identical stylesheet would still restyle every HUD widget.
        if self.style.as_ref().is_some_and(|(_, old)| old == text) {
            return;
        }
        if let Some((old, _)) = self.style.replace((provider.clone(), text.to_owned())) {
            gtk::style_context_remove_provider_for_display(&self.display, &old);
        }
        gtk::style_context_add_provider_for_display(&self.display, &provider, 800);
    }
    /// Arguments after the operation: `apply JSON`, `preview JSON [TOKEN]`, `stop-preview [TOKEN]`,
    /// `status`. The JSON is a patch: the keys it lists change, everything else stays as it is on
    /// disk. A complete settings object (the original format) is a patch of every key. Returns
    /// text for the caller's stdout.
    fn update(&mut self, operation: &str, args: &[Option<&str>]) -> Result<Option<String>, String> {
        let arg = |i: usize| args.get(i).copied().flatten();
        match operation {
            "status" => {
                let report = self.hud.borrow().status().report();
                return serde_json::to_string(&report)
                    .map(Some)
                    .map_err(|e| e.to_string());
            }
            "record-start" => {
                return report(&Overlay::record_start(&self.hud)?);
            }
            "record-stop" => return report(&Overlay::record_stop(&self.hud)),
            "record-status" => return report(&self.hud.borrow().record_status()),
            "apply" | "preview" => {
                let preview = operation == "preview";
                let owner = if preview { token(arg(1))? } else { None };
                if preview {
                    self.previews.admit(owner)?;
                }
                let patch = patch(arg(0).ok_or("缺少設定資料")?)?;
                // Validate against the file as it is now, so nothing is saved if it cannot apply.
                let merged = Config::preview(&patch).map_err(|e| e.to_string())?;
                if !merged.auto_detect && merged.target.trim().is_empty() {
                    return Err("請輸入遊戲執行檔名稱".into());
                }
                if patch.contains_key("css") {
                    provider(&merged.css)?;
                }
                let config = if preview {
                    self.previews.begin(owner);
                    merged
                } else {
                    let saved = Config::update(&patch).map_err(|e| format!("無法儲存設定：{e}"))?;
                    self.applied = saved.clone();
                    self.previews.applied();
                    saved
                };
                // The saved config can contain a stylesheet another editor applied after the
                // validation read. Use the same config for both the stylesheet and the HUD.
                let (css, text) = match provider(&config.css) {
                    Ok(css) => (css, config.css.as_str()),
                    Err(_) => (provider("")?, ""),
                };
                self.set_style(css, text);
                Overlay::set_preview(&self.hud, preview, config);
                // Only the new tile patch protocol expects a reply. Send back the merged
                // layout so subsequent edits start from what was actually saved.
                if !preview && patch.get("tiles").is_some_and(serde_json::Value::is_object) {
                    return serde_json::to_string(
                        &serde_json::json!({"tiles": &self.applied.tiles}),
                    )
                    .map(Some)
                    .map_err(|e| e.to_string());
                }
            }
            "stop-preview" => {
                // Dash sends this on every unload and visibility change, also after a preview
                // ended or another session took it over; only the owner's stop restores.
                if !self.previews.stop(token(arg(0))?) {
                    return Ok(None);
                }
                // Another editor may have saved while the preview was up; restore what is on disk.
                if let Ok(current) = Config::load() {
                    self.applied = current;
                }
                let (css, text) = match provider(&self.applied.css) {
                    Ok(css) => (css, self.applied.css.clone()),
                    Err(_) => (provider("")?, String::new()),
                };
                self.set_style(css, &text);
                Overlay::set_preview(&self.hud, false, self.applied.clone());
            }
            _ => return Err("未知的 Vitals Monitor 操作".into()),
        }
        Ok(None)
    }
}

fn report(report: &RecordingReport) -> Result<Option<String>, String> {
    serde_json::to_string(report)
        .map(Some)
        .map_err(|e| e.to_string())
}

/// The settings object of an `apply` or `preview` request.
fn patch(text: &str) -> Result<Patch, String> {
    match serde_json::from_str::<serde_json::Value>(text) {
        Ok(serde_json::Value::Object(map)) => Ok(map),
        Ok(_) => Err("設定資料必須是 JSON 物件".into()),
        Err(e) => Err(e.to_string()),
    }
}

/// Parses a stylesheet. GTK 4 reports syntax problems through the `parsing-error` signal instead
/// of a return value, so the first error is collected and turned back into an `Err`. Parser
/// warnings (a different error domain) do not reject the stylesheet.
pub fn stylesheet(text: &str) -> Result<CssProvider, String> {
    let css = CssProvider::new();
    let errors = Rc::new(RefCell::new(Vec::<String>::new()));
    let sink = Rc::clone(&errors);
    css.connect_parsing_error(move |_, section, error| {
        if error.kind::<CssParserError>().is_some() {
            let start = section.start_location();
            sink.borrow_mut().push(format!(
                "{}:{}: {}",
                start.lines() + 1,
                start.line_chars() + 1,
                error.message()
            ));
        }
    });
    css.load_from_string(text);
    let first = errors.borrow().first().cloned();
    first.map_or(Ok(css), Err)
}

fn provider(text: &str) -> Result<CssProvider, String> {
    stylesheet(text).map_err(|e| format!("CSS 語法有誤：{e}"))
}

/// What a client may rely on. Clients that see no list assume the original protocol, in which every
/// request carries the complete settings.
const CAPABILITIES: &[&str] = &[
    "patch",
    "tile_patch",
    "status",
    "gpu",
    "profiles",
    "recording",
];

pub fn read_config() -> i32 {
    let document = Config::load().and_then(|config| {
        let mut value = serde_json::to_value(config)?;
        value["capabilities"] = CAPABILITIES.into();
        serde_json::to_string(&value).map_err(Into::into)
    });
    match document {
        Ok(json) => {
            println!("{json}");
            0
        }
        Err(e) => {
            eprintln!("無法讀取設定：{e}");
            1
        }
    }
}

/// Only a tokenless legacy stop, or a status request, may skip a service that is not running.
/// A tagged stop (valid or not) can outrun the startup its preview triggered, so it must start the
/// service like a preview does: the Type=dbus unit makes `start` wait until the owner appears, and
/// the late preview is then cancelled instead of showing. An invalid tag is rejected by the
/// service, not treated as legacy. A status request must not start the HUD just to describe it.
fn active_only(args: &[String]) -> bool {
    let op = args.get(2).map(String::as_str);
    matches!(op, Some("status" | "record-status" | "record-stop"))
        || (op == Some("stop-preview")
            && matches!(token(args.get(3).map(String::as_str)), Ok(None)))
}

/// What `--control status` prints when the service is not running.
const STOPPED: &str = r#"{"version":1,"service":"stopped","rows":[]}"#;

/// What the recording commands print when the service is not running: nothing is recording.
const NOT_RECORDING: &str = r#"{"active":false,"saving":false,"current":null,"last":null}"#;

/// Query the actual state, rather than interpreting all nonzero `is-active`
/// exit codes (including bus failures) as a successful stop.
fn service_ready(query: bool) -> Result<bool, String> {
    let mut command = Command::new("systemctl");
    command.arg("--user");
    if query {
        command.args(["show", "--property=ActiveState", "--value"]);
    } else {
        command.arg("start");
    }
    let output = command
        .arg("vitals-monitor-overlay.service")
        .output()
        .map_err(|e| format!("無法執行 systemctl：{e}"))?;
    if !output.status.success() {
        return Err(format!(
            "systemctl ({})：{}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    if !query {
        return Ok(true);
    }
    match String::from_utf8_lossy(&output.stdout).trim() {
        "active" | "reloading" => Ok(true),
        "inactive" | "failed" => Ok(false),
        state => Err(format!("無法確認面板服務狀態（{state}），請稍後再試。")),
    }
}

pub fn control(args: &[String]) -> i32 {
    match service_ready(active_only(args)) {
        Ok(true) => run(args),
        Ok(false) => {
            match args.get(2).map(String::as_str) {
                Some("status") => println!("{STOPPED}"),
                Some("record-status" | "record-stop") => println!("{NOT_RECORDING}"),
                _ => (),
            }
            0
        }
        Err(error) => {
            eprintln!("{error}");
            1
        }
    }
}

pub fn run(args: &[String]) -> i32 {
    let app = Application::new(
        Some("io.github.vitalsmonitor.Overlay"),
        gio::ApplicationFlags::HANDLES_COMMAND_LINE,
    );
    app.connect_startup(crate::graceful_shutdown);
    let state = RefCell::new(None::<Session>);
    app.connect_command_line(move |app, line| {
        let args = line.arguments();
        let argument = |i| {
            args.get(i)
                .and_then(|arg: &std::ffi::OsString| arg.to_str())
        };
        let result = (|| {
            let mut state = state.borrow_mut();
            if state.is_none() && argument(1) == Some("control") {
                return Err("面板服務未回應，請確認服務狀態後重試。".into());
            }
            if state.is_none() {
                *state = Some(Session::new(app)?);
            }
            if argument(1) == Some("control") {
                return state
                    .as_mut()
                    .expect("initialized session")
                    .update(argument(2).ok_or("缺少操作")?, &[argument(3), argument(4)]);
            }
            Ok::<_, String>(None)
        })();
        if let Ok(Some(text)) = &result
            && let Ok(message) = CString::new(text.as_str())
        {
            // Goes to the caller's stdout. A constant format keeps the text inert.
            unsafe {
                gio::ffi::g_application_command_line_print(
                    line.to_glib_none().0,
                    c"%s\n".as_ptr(),
                    message.as_ptr(),
                );
            }
        }
        if let Err(error) = result {
            if let Ok(message) = CString::new(error) {
                // GLib forwards stderr to the D-Bus caller. A constant format keeps CSS text inert.
                unsafe {
                    gio::ffi::g_application_command_line_printerr(
                        line.to_glib_none().0,
                        c"%s\n".as_ptr(),
                        message.as_ptr(),
                    );
                }
            }
            return glib::ExitCode::FAILURE;
        }
        glib::ExitCode::SUCCESS
    });
    i32::from(app.run_with_args(args).get())
}

#[cfg(test)]
mod tests {
    use super::{CANCELLED_TOKENS, Previews, token};

    #[test]
    fn stop_that_overtakes_its_preview_cancels_it() {
        let mut p = Previews::default();
        assert!(!p.stop(Some("a")), "nothing to restore yet");
        assert!(p.admit(Some("a")).is_err(), "late preview of a closed page");
        assert!(!p.active());
    }

    #[test]
    fn token_survives_updates_until_its_stop() {
        let mut p = Previews::default();
        for _ in 0..3 {
            p.admit(Some("a")).unwrap();
            p.begin(Some("a"));
        }
        assert!(p.stop(Some("a")));
        assert!(!p.active());
        assert!(p.admit(Some("a")).is_err());
        p.admit(Some("b")).unwrap();
    }

    #[test]
    fn older_cancellation_leaves_a_newer_preview_alone() {
        let mut p = Previews::default();
        p.begin(Some("old"));
        p.begin(Some("new"));
        assert!(!p.stop(Some("old")));
        assert!(p.active());
        assert!(p.stop(Some("new")));
        // A cancellation for a page that never previewed also leaves the live one alone.
        p.begin(Some("live"));
        assert!(!p.stop(Some("closed-page")));
        assert!(p.active());
    }

    #[test]
    fn tokenless_clients_keep_the_old_protocol() {
        let mut p = Previews::default();
        assert!(!p.stop(None));
        p.admit(None).unwrap();
        p.begin(None);
        assert!(
            !p.stop(Some("x")),
            "a token stop cannot close an anonymous preview"
        );
        assert!(p.stop(None));
        p.begin(Some("t"));
        assert!(p.stop(None), "legacy stop still closes any preview");
        p.begin(Some("t2"));
        p.applied();
        assert!(!p.active());
        assert!(!p.stop(Some("t2")));
    }

    #[test]
    fn cancelled_tokens_are_bounded() {
        let mut p = Previews::default();
        for i in 0..CANCELLED_TOKENS + 10 {
            p.stop(Some(&i.to_string()));
            p.stop(Some(&i.to_string()));
        }
        assert_eq!(p.cancelled.len(), CANCELLED_TOKENS);
        assert!(p.admit(Some("0")).is_ok(), "oldest forgotten");
        assert!(p.admit(Some(&(CANCELLED_TOKENS + 9).to_string())).is_err());
    }

    #[test]
    fn only_tokenless_stop_skips_a_cold_service() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let base = ["vitals", "control"];
        let with = |rest: &[&str]| a(&[&base[..], rest].concat());
        assert!(super::active_only(&with(&["stop-preview"])));
        assert!(super::active_only(&with(&["stop-preview", ""])));
        assert!(!super::active_only(&with(&["stop-preview", "tag"])));
        assert!(!super::active_only(&with(&["stop-preview", "a\nb"])));
        assert!(!super::active_only(&with(&["preview", "{}"])));
        assert!(
            super::active_only(&with(&["status"])),
            "a status request must not start the HUD"
        );
        assert!(!super::active_only(&with(&["apply", "{}"])));
    }

    #[test]
    fn recording_queries_and_stop_do_not_start_the_service() {
        let a = |op: &str| ["vitals", "control", op].map(String::from).to_vec();
        assert!(super::active_only(&a("record-status")));
        assert!(super::active_only(&a("record-stop")));
        assert!(!super::active_only(&a("record-start")));
        let idle: serde_json::Value = serde_json::from_str(super::NOT_RECORDING).unwrap();
        let live = serde_json::to_value(crate::status::RecordingReport::default()).unwrap();
        assert_eq!(
            idle, live,
            "a stopped service reports what an idle one does"
        );
    }

    #[test]
    fn tokens_are_optional_and_bounded() {
        assert_eq!(token(None), Ok(None));
        assert_eq!(token(Some("")), Ok(None));
        assert_eq!(token(Some("m3k9-1x2")), Ok(Some("m3k9-1x2")));
        assert!(token(Some(&"x".repeat(129))).is_err());
        assert!(token(Some("a\nb")).is_err());
    }
}
