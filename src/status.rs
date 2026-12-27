//! A small snapshot of what the HUD is reading right now, for the diagnostics views.
//!
//! The HUD already knows all of this while it samples; building a snapshot only copies it out, on
//! request. Nothing here polls, spawns or reads files, so a HUD nobody asks about pays nothing.
//! Later features add fields (every field has a default, and `version` says which fields to
//! expect), so consumers should ignore what they do not know.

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

#[derive(Clone, Debug, PartialEq, Serialize)]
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
        0..=999 => "不到 1 秒".into(),
        1000..=59_999 => format!("{} 秒", ms / 1000),
        60_000..=3_599_999 => format!("{} 分鐘", ms / 60_000),
        _ => format!("{} 小時", ms / 3_600_000),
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
            (Some(ms), Some(at)) => format!("上次成功取樣：{}前（{}）", age(ms), clock(at)),
            _ => "尚未成功取樣".into(),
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
        ]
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
                format!("{} · PID {pid}", p.name.as_deref().unwrap_or("（未知名稱）")),
            ),
            (Detection::Inactive, _) => (
                Level::Info,
                "面板未啟用，尚未偵測。啟用面板，或按「預覽」即可開始偵測。".into(),
            ),
            _ if p.mode == "auto" => (
                Level::Warn,
                "找不到遊戲程序。自動偵測只認 Wine/Proton 或 Steam 啟動的程序；請確認遊戲已啟動，並檢查黑名單。".into(),
            ),
            _ => (
                Level::Warn,
                format!(
                    "找不到「{}」。請確認遊戲已啟動，且「遊戲執行檔」與程序名稱一致。",
                    p.name.as_deref().unwrap_or("")
                ),
            ),
        };
        Row {
            label: "遊戲程序",
            text,
            level,
        }
    }

    fn ngx_row(&self) -> Row {
        let s = &self.ngx;
        let path = if s.path.is_empty() {
            "（未設定）"
        } else {
            &s.path
        };
        let (level, text) = match s.state {
            NgxState::NotRequested => (Level::Info, "未使用：沒有啟用 FPS 或影格相關項目。".into()),
            NgxState::WaitingForGame => (Level::Info, "等待遊戲程序。".into()),
            NgxState::Idle => (Level::Info, "面板目前未顯示，不取樣。".into()),
            NgxState::Missing if s.path.is_empty() => (
                Level::Warn,
                "尚未設定影格日誌路徑，沒有原生 FPS。請在上方填入 NGX 影格日誌。".into(),
            ),
            NgxState::Missing => (
                Level::Warn,
                format!("找不到 {path}。請確認路徑，以及遊戲已啟用 dlssg 影格日誌輸出。"),
            ),
            NgxState::Unreadable => (
                Level::Warn,
                format!("無法讀取 {path}。請檢查檔案權限，或該路徑是否為檔案。"),
            ),
            NgxState::Stale => (
                Level::Warn,
                format!(
                    "日誌已 {} 未更新。遊戲可能在選單、暫停，或日誌輸出已停止。{}",
                    age(s.file_age_ms.unwrap_or(0)),
                    s.last()
                ),
            ),
            NgxState::NoData => (
                Level::Warn,
                format!(
                    "可讀取 {path}，但沒有可辨識的影格資料。請確認這是 dlssg 的 frame_timing 日誌。{}",
                    s.last()
                ),
            ),
            NgxState::Ok => (Level::Ok, format!("正常。{}", s.last())),
        };
        Row {
            label: "NGX 日誌",
            text,
            level,
        }
    }

    fn gnumon_row(&self) -> Row {
        let s = &self.gnumon;
        let path = if s.path.is_empty() {
            "（未設定）"
        } else {
            &s.path
        };
        let (level, text) = match s.state {
            GnumonState::NotRequested => (Level::Info, "未使用：輸出 FPS 項目未啟用。".into()),
            GnumonState::WaitingForGame => (Level::Info, "等待遊戲程序。".into()),
            GnumonState::Idle => (Level::Info, "面板目前未顯示，不取樣。".into()),
            GnumonState::Unavailable => (
                Level::Warn,
                format!(
                    "無法執行 GNUMON CLI：{path}。請確認路徑存在且可執行；在此之前輸出 FPS 只能由 NGX 日誌估算。"
                ),
            ),
            GnumonState::NoRing => (
                Level::Warn,
                "遊戲尚未建立 GNUMON 擷取通道（/dev/shm/gnumon_ring_PID）。需要以 GNUMON 啟動遊戲；在此之前輸出 FPS 只能由 NGX 日誌估算。".into(),
            ),
            GnumonState::NoData => (
                Level::Warn,
                format!("已連線但沒有收到 FPS 資料。{}", s.last()),
            ),
            GnumonState::Ok => (Level::Ok, format!("正常。{}", s.last())),
        };
        Row {
            label: "GNUMON",
            text,
            level,
        }
    }

    fn frames_row(&self) -> Row {
        let name = |o: Option<Origin>| match o {
            Some(Origin::Ngx) => "NGX 日誌",
            Some(Origin::Gnumon) => "GNUMON 擷取",
            Some(Origin::NgxEstimate) => "NGX 日誌估算（非實測）",
            None => "無資料",
        };
        let f = self.frames;
        if !f.shown || !self.sampling {
            return Row {
                label: "目前影格來源",
                text: if f.shown {
                    "面板未顯示，沒有即時數據。"
                } else {
                    "FPS 項目未啟用，面板不顯示幀率。"
                }
                .into(),
                level: Level::Info,
            };
        }
        let text = format!("原生：{}；輸出：{}", name(f.native), name(f.output));
        let level = if f.native.is_some() || f.output.is_some() {
            Level::Ok
        } else {
            Level::Warn
        };
        Row {
            label: "目前影格來源",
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
            },
            ngx: Source::new(NgxState::Ok, "/log").sampled(Some(1500)),
            gnumon: Source::new(GnumonState::NoRing, "/bin/gnumon"),
            frames: Frames {
                shown: true,
                native: Some(Origin::Ngx),
                output: Some(Origin::NgxEstimate),
            },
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
        assert_eq!(json["rows"].as_array().unwrap().len(), 4);
    }
}
