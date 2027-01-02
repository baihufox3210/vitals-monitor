//! A small snapshot of what the HUD is reading right now, for the diagnostics views.
//!
//! The HUD already knows all of this while it samples; building a snapshot only copies it out, on
//! request. Nothing here polls, spawns or reads files, so a HUD nobody asks about pays nothing.
//! Later features add fields (every field has a default, and `version` says which fields to
//! expect), so consumers should ignore what they do not know.

use crate::i18n::{tr, trf};
use crate::recording::{RecordingStatus, RecordingSummary};
use serde::Serialize;
use std::time::{SystemTime, UNIX_EPOCH};

pub const VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Detection {
    /// The HUD is off and not previewing, so nobody is looking for the game.
    Inactive,
    Searching,
    Found,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Process {
    pub detection: Detection,
    /// `target` (a configured executable name) or `auto`.
    pub mode: &'static str,
    pub name: Option<String>,
    pub pid: Option<u32>,
    /// Steam app ID of the tracked process, when it has one.
    pub steam_app_id: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NgxState {
    /// No enabled tile reads frame data.
    NotRequested,
    WaitingForGame,
    /// The HUD is not shown, so it is not sampling.
    Idle,
    Missing,
    Unreadable,
    /// The file exists but has not been written to for a few seconds.
    Stale,
    NoData,
    Ok,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GnumonState {
    NotRequested,
    WaitingForGame,
    Idle,
    /// The CLI cannot be started: unset, missing or not executable.
    Unavailable,
    /// The game has not created GNUMON's capture ring.
    NoRing,
    NoData,
    Ok,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Source<S> {
    pub state: S,
    pub path: String,
    /// How long ago this source last produced a usable sample, for this game process.
    pub last_sample_age_ms: Option<u64>,
    pub last_sample_unix_ms: Option<u64>,
    /// How long ago the file was last written (NGX only), when that was the problem.
    pub file_age_ms: Option<u64>,
}

/// Where a displayed number came from. Never guessed: an estimate says so.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Ngx,
    Gnumon,
    NgxEstimate,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Frames {
    /// Whether an FPS tile is enabled; without one nothing is shown, so nothing has a source.
    pub shown: bool,
    pub native: Option<Origin>,
    pub output: Option<Origin>,
}

/// Which per-game profile shapes the HUD right now.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ProfileState {
    /// The applied profile; `None` means the global settings are in effect.
    pub active: Option<String>,
    /// `steam_app_id` or `executable`.
    pub matched_by: Option<&'static str>,
    /// Why profiles cannot be used (for example an unreadable store); global settings apply.
    pub error: Option<String>,
}

/// What `record-start`, `record-stop`, `record-status` print, and `Status::recording`.
#[derive(Clone, Debug, Default, Serialize)]
pub struct RecordingReport {
    pub active: bool,
    pub saving: bool,
    pub current: Option<RecordingStatus>,
    /// The most recent finished recording since the HUD service started.
    pub last: Option<RecordingSummary>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Status {
    pub version: u32,
    pub unix_ms: u64,
    /// Whether the HUD is currently sampling (visible).
    pub sampling: bool,
    pub preview: bool,
    pub process: Process,
    pub ngx: Source<NgxState>,
    pub gnumon: Source<GnumonState>,
    pub frames: Frames,
    pub profile: ProfileState,
    pub recording: RecordingReport,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Ok,
    Info,
    Warn,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Row {
    /// Stable across languages, for views that look a row up.
    pub id: &'static str,
    pub label: &'static str,
    pub text: String,
    pub level: Level,
}

/// What `--control status` prints: the snapshot and the lines every view shows for it.
#[derive(Serialize)]
pub struct Report {
    #[serde(flatten)]
    pub status: Status,
    pub rows: Vec<Row>,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

pub fn clock(unix_ms: u64) -> String {
    let secs = (unix_ms / 1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
        return String::new();
    }
    format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
}

pub fn age(ms: u64) -> String {
    match ms {
        0..=999 => tr("不到 1 秒").into(),
        1000..=59_999 => trf("{0} 秒", &[&(ms / 1000)]),
        60_000..=3_599_999 => trf("{0} 分鐘", &[&(ms / 60_000)]),
        _ => trf("{0} 小時", &[&(ms / 3_600_000)]),
    }
}

impl<S> Source<S> {
    pub fn new(state: S, path: &str) -> Self {
        Self {
            state,
            path: path.to_owned(),
            last_sample_age_ms: None,
            last_sample_unix_ms: None,
            file_age_ms: None,
        }
    }

    pub fn sampled(mut self, age_ms: Option<u64>) -> Self {
        self.last_sample_age_ms = age_ms;
        self.last_sample_unix_ms = age_ms.map(|age| now_ms().saturating_sub(age));
        self
    }

    fn last(&self) -> String {
        match (self.last_sample_age_ms, self.last_sample_unix_ms) {
            (Some(ms), Some(at)) => trf("上次成功取樣：{0}前（{1}）", &[&age(ms), &clock(at)]),
            _ => tr("尚未成功取樣").into(),
        }
    }
}

impl Status {
    /// The lines for a diagnostics view. Text states what is known and what to do about it, and
    /// never names a source for a number that does not have one.
    pub fn rows(&self) -> Vec<Row> {
        vec![
            self.process_row(),
            self.ngx_row(),
            self.gnumon_row(),
            self.frames_row(),
            self.profile_row(),
            self.recording_row(),
        ]
    }

    fn profile_row(&self) -> Row {
        let p = &self.profile;
        let (level, text) = match (&p.active, &p.error) {
            (Some(name), Some(error)) => (
                Level::Warn,
                trf("無法重新載入設定檔，沿用「{0}」：{1}", &[&name, &error]),
            ),
            (Some(name), None) => (
                Level::Ok,
                trf(
                    "使用「{0}」（{1}）",
                    &[
                        &name,
                        &if p.matched_by == Some("steam_app_id") {
                            tr("依 Steam ID 符合")
                        } else {
                            tr("依執行檔名稱符合")
                        },
                    ],
                ),
            ),
            (None, Some(error)) => (
                Level::Warn,
                trf("無法讀取設定檔，改用全域設定：{0}", &[&error]),
            ),
            (None, None) => (
                Level::Info,
                tr("沒有符合的遊戲設定檔，使用全域設定。").into(),
            ),
        };
        Row {
            id: "profile",
            label: tr("遊戲設定檔"),
            text,
            level,
        }
    }

    fn recording_row(&self) -> Row {
        let r = &self.recording;
        let (level, text) = match (&r.current, &r.last) {
            (Some(now), _) => (
                if now.error.is_some() || now.truncated {
                    Level::Warn
                } else {
                    Level::Ok
                },
                trf(
                    "錄製中：{0} 筆，已 {1}（{2}）{3}",
                    &[
                        &now.samples,
                        &age(now.elapsed_ms),
                        &now.csv_path,
                        &match (&now.error, now.truncated) {
                            (Some(e), _) => trf(" 寫入失敗：{0}", &[&e]),
                            (None, true) => tr(" 已達筆數上限，不再記錄。").into(),
                            _ => String::new(),
                        },
                    ],
                ),
            ),
            (None, Some(last)) => (
                if last.status == "completed" {
                    Level::Info
                } else {
                    Level::Warn
                },
                trf("上次錄製：{0} 筆（{1}）", &[&last.samples, &last.csv_path]),
            ),
            (None, None) if r.saving => (Level::Info, tr("已停止錄製，正在儲存摘要…").into()),
            (None, None) => (Level::Info, tr("未錄製。").into()),
        };
        Row {
            id: "recording",
            label: tr("錄製"),
            text,
            level,
        }
    }

    pub fn report(self) -> Report {
        let rows = self.rows();
        Report { status: self, rows }
    }

    fn process_row(&self) -> Row {
        let p = &self.process;
        let (level, text) = match (p.detection, p.pid) {
            (Detection::Found, Some(pid)) => (
                Level::Ok,
                format!(
                    "{} · PID {pid}",
                    p.name.as_deref().unwrap_or(tr("（未知名稱）"))
                ),
            ),
            (Detection::Inactive, _) => (
                Level::Info,
                tr("面板未啟用，尚未偵測。啟用面板，或按「預覽」即可開始偵測。").into(),
            ),
            _ if p.mode == "auto" => (
                Level::Warn,
                tr("找不到遊戲程序。請確認遊戲已啟動，且沒有被排除。").into(),
            ),
            _ => (
                Level::Warn,
                trf(
                    "找不到「{0}」。請確認遊戲已啟動，且「遊戲執行檔」與程序名稱一致。",
                    &[&p.name.as_deref().unwrap_or("")],
                ),
            ),
        };
        Row {
            id: "process",
            label: tr("遊戲程序"),
            text,
            level,
        }
    }

    fn ngx_row(&self) -> Row {
        let s = &self.ngx;
        let path = if s.path.is_empty() {
            tr("（未設定）")
        } else {
            &s.path
        };
        let (level, text) = match s.state {
            NgxState::NotRequested => (
                Level::Info,
                tr("未使用：沒有啟用 FPS 或影格相關項目。").into(),
            ),
            NgxState::WaitingForGame => (Level::Info, tr("等待遊戲程序。").into()),
            NgxState::Idle => (Level::Info, tr("面板目前未顯示，不取樣。").into()),
            NgxState::Missing if s.path.is_empty() => (
                Level::Warn,
                tr("尚未設定影格日誌路徑，沒有原生 FPS。請在上方填入 NGX 影格日誌。").into(),
            ),
            NgxState::Missing => (
                Level::Warn,
                trf(
                    "找不到 {0}。請確認路徑，以及遊戲已啟用 dlssg 影格日誌輸出。",
                    &[&path],
                ),
            ),
            NgxState::Unreadable => (
                Level::Warn,
                trf(
                    "無法讀取 {0}。請檢查檔案權限，或該路徑是否為檔案。",
                    &[&path],
                ),
            ),
            NgxState::Stale => (
                Level::Warn,
                trf(
                    "日誌已 {0} 未更新。遊戲可能在選單、暫停，或日誌輸出已停止。{1}",
                    &[&age(s.file_age_ms.unwrap_or(0)), &s.last()],
                ),
            ),
            NgxState::NoData => (
                Level::Warn,
                trf(
                    "可讀取 {0}，但沒有可辨識的影格資料。請確認這是 dlssg 的 frame_timing 日誌。{1}",
                    &[&path, &s.last()],
                ),
            ),
            NgxState::Ok => (Level::Ok, trf("正常。{0}", &[&s.last()])),
        };
        Row {
            id: "ngx",
            label: tr("NGX 日誌"),
            text,
            level,
        }
    }

    fn gnumon_row(&self) -> Row {
        let s = &self.gnumon;
        let path = if s.path.is_empty() {
            tr("（未設定）")
        } else {
            &s.path
        };
        let (level, text) = match s.state {
            GnumonState::NotRequested => (Level::Info, tr("未使用：輸出 FPS 項目未啟用。").into()),
            GnumonState::WaitingForGame => (Level::Info, tr("等待遊戲程序。").into()),
            GnumonState::Idle => (Level::Info, tr("面板目前未顯示，不取樣。").into()),
            GnumonState::Unavailable => (
                Level::Warn,
                trf("無法執行 GNUMON CLI：{0}。請確認路徑存在且可執行；在此之前輸出 FPS 只能由 NGX 日誌估算。", &[&path]),
            ),
            GnumonState::NoRing => (
                Level::Warn,
                tr("遊戲尚未建立 GNUMON 擷取通道（/dev/shm/gnumon_ring_PID）。需要以 GNUMON 啟動遊戲；在此之前輸出 FPS 只能由 NGX 日誌估算。").into(),
            ),
            GnumonState::NoData => (
                Level::Warn,
                trf("已連線但沒有收到 FPS 資料。{0}", &[&s.last()]),
            ),
            GnumonState::Ok => (Level::Ok, trf("正常。{0}", &[&s.last()])),
        };
        Row {
            id: "gnumon",
            label: "GNUMON",
            text,
            level,
        }
    }

    fn frames_row(&self) -> Row {
        let name = |o: Option<Origin>| match o {
            Some(Origin::Ngx) => tr("NGX 日誌"),
            Some(Origin::Gnumon) => tr("GNUMON 擷取"),
            Some(Origin::NgxEstimate) => tr("NGX 日誌估算（非實測）"),
            None => tr("無資料"),
        };
        let f = self.frames;
        if !f.shown || !self.sampling {
            return Row {
                id: "frames",
                label: tr("目前影格來源"),
                text: if f.shown {
                    tr("面板未顯示，沒有即時數據。")
                } else {
                    tr("FPS 項目未啟用，面板不顯示幀率。")
                }
                .into(),
                level: Level::Info,
            };
        }
        let text = trf("原生：{0}；輸出：{1}", &[&name(f.native), &name(f.output)]);
        let level = if f.native.is_some() || f.output.is_some() {
            Level::Ok
        } else {
            Level::Warn
        };
        Row {
            id: "frames",
            label: tr("目前影格來源"),
            text,
            level,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Status {
        Status {
            version: VERSION,
            unix_ms: 0,
            sampling: true,
            preview: false,
            process: Process {
                detection: Detection::Found,
                mode: "target",
                name: Some("Game.exe".into()),
                pid: Some(4242),
                steam_app_id: None,
            },
            ngx: Source::new(NgxState::Ok, "/log").sampled(Some(1500)),
            gnumon: Source::new(GnumonState::NoRing, "/bin/gnumon"),
            frames: Frames {
                shown: true,
                native: Some(Origin::Ngx),
                output: Some(Origin::NgxEstimate),
            },
            profile: ProfileState::default(),
            recording: RecordingReport::default(),
        }
    }

    #[test]
    fn describes_process_and_never_labels_an_estimate_as_measured() {
        let rows = base().rows();
        assert!(rows[0].text.contains("Game.exe") && rows[0].text.contains("4242"));
        assert!(rows[1].text.contains("1 秒") && rows[1].level == Level::Ok);
        assert_eq!(rows[2].level, Level::Warn);
        assert!(rows[2].text.contains("估算"));
        assert!(rows[3].text.contains("輸出：NGX 日誌估算（非實測）"));
        assert!(!rows[3].text.contains("GNUMON"));
    }

    #[test]
    fn failure_states_say_what_to_do() {
        let mut s = base();
        s.process = Process {
            detection: Detection::Searching,
            mode: "target",
            name: Some("Game.exe".into()),
            pid: None,
            steam_app_id: None,
        };
        assert!(s.rows()[0].text.contains("找不到「Game.exe」"));
        s.process.detection = Detection::Inactive;
        assert!(s.rows()[0].text.contains("預覽"));
        s.ngx = Source::new(NgxState::Missing, "");
        assert!(s.rows()[1].text.contains("尚未設定"));
        s.ngx = Source::new(NgxState::Unreadable, "/log");
        assert!(s.rows()[1].text.contains("權限"));
        s.ngx = Source::new(NgxState::NoData, "/log");
        assert!(s.rows()[1].text.contains("尚未成功取樣"));
        s.gnumon = Source::new(GnumonState::Unavailable, "/nope");
        assert!(s.rows()[2].text.contains("/nope"));
        s.frames = Frames {
            shown: true,
            ..Frames::default()
        };
        assert!(s.rows()[3].text.contains("原生：無資料；輸出：無資料"));
        assert_eq!(s.rows()[3].level, Level::Warn);
    }

    #[test]
    fn age_text_is_coarse() {
        assert_eq!(age(400), "不到 1 秒");
        assert_eq!(age(2500), "2 秒");
        assert_eq!(age(125_000), "2 分鐘");
    }

    #[test]
    fn report_json_flattens_status_and_rows() {
        let json = serde_json::to_value(base().report()).unwrap();
        assert_eq!(json["version"], 1);
        assert_eq!(json["process"]["pid"], 4242);
        assert_eq!(json["frames"]["output"], "ngx_estimate");
        assert_eq!(json["rows"].as_array().unwrap().len(), 6);
        assert_eq!(json["recording"]["active"], false);
        assert!(json["recording"]["last"].is_null());
        assert!(json["profile"]["active"].is_null());
    }

    #[test]
    fn profile_and_recording_rows_say_what_is_in_effect() {
        let mut s = base();
        assert_eq!(s.rows()[4].level, Level::Info);
        assert!(s.rows()[4].text.contains("全域"));
        s.profile = ProfileState {
            active: Some("Wuwa".into()),
            matched_by: Some("steam_app_id"),
            error: None,
        };
        assert!(s.rows()[4].text.contains("Wuwa") && s.rows()[4].text.contains("Steam ID"));
        s.profile = ProfileState {
            error: Some("corrupt".into()),
            ..ProfileState::default()
        };
        assert_eq!(s.rows()[4].level, Level::Warn);
        assert_eq!(s.rows()[5].text, "未錄製。");
        s.recording = RecordingReport {
            active: true,
            saving: false,
            current: Some(RecordingStatus {
                csv_path: "/s/a.csv".into(),
                game: Some("Game.exe".into()),
                elapsed_ms: 5000,
                samples: 4,
                truncated: false,
                error: None,
            }),
            last: None,
        };
        assert!(s.rows()[5].text.contains("4 筆") && s.rows()[5].text.contains("/s/a.csv"));
        assert_eq!(s.rows()[5].level, Level::Ok);
    }

    #[test]
    fn profile_reload_error_is_visible() {
        let mut s = base();
        s.profile.active = Some("Cached".into());
        s.profile.error = Some("reload failed".into());
        let row = s.profile_row();
        assert_eq!(row.level, Level::Warn);
        assert!(row.text.contains("Cached"));
    }
}
