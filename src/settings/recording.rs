//! Starts and stops a recording, and shows the last one.

use super::{
    session::{Last, Session},
    widgets::{self, label},
};
use crate::i18n::{tr, trf};
use gtk::{Box as GtkBox, Orientation, gio, prelude::*};
use std::rc::Rc;

fn clock(ms: u64) -> String {
    let secs = ms / 1000;
    format!("{:02}:{:02}", secs / 60, secs % 60)
}

fn detail(game: Option<&str>, samples: u64, truncated: bool) -> String {
    let mut parts: Vec<String> = game.map(Into::into).into_iter().collect();
    parts.push(trf("{0} 筆", &[&samples]));
    if truncated {
        parts.push(tr("已達筆數上限").into());
    }
    parts.join(" · ")
}

fn number(value: Option<f64>, unit: &str) -> String {
    value.map_or_else(|| "--".into(), |value| format!("{value:.1} {unit}"))
}

pub fn build(session: &Rc<Session>) -> GtkBox {
    let page = widgets::page();

    let panel = GtkBox::new(Orientation::Horizontal, 12);
    panel.add_css_class("card");
    panel.add_css_class("recorder");
    let words = GtkBox::new(Orientation::Vertical, 4);
    words.set_hexpand(true);
    words.set_valign(gtk::Align::Center);
    let state = label("", "state");
    let info = widgets::message("muted");
    words.append(&state);
    words.append(&info);
    panel.append(&words);
    let toggle = widgets::button(tr("開始錄製"), "primary");
    panel.append(&toggle);
    page.append(&panel);

    let owner = Rc::clone(session);
    toggle.connect_clicked(move |_| {
        // Without a known state, stopping is the harmless request.
        let active = owner
            .report()
            .map_or(true, |report| report.recording.active);
        owner.record(if active {
            "record-stop"
        } else {
            "record-start"
        });
    });

    let last = widgets::section(&page, tr("上次錄製"));
    let value = |title: &str| {
        let value = label("", "value");
        widgets::row(&last, title, &value);
        value
    };
    let summary = label("", "muted");
    summary.set_ellipsize(gtk::pango::EllipsizeMode::End);
    let summary_row = widgets::row(&last, tr("遊戲"), &summary);
    let duration = value(tr("長度"));
    let native = value(tr("平均原生 FPS"));
    let output = value(tr("平均輸出 FPS"));
    let p95 = value(tr("影格時間 P95"));
    let folder = widgets::button(tr("開啟資料夾"), "tinted");
    let file_row = widgets::row(&last, tr("檔案"), &folder);
    file_row.copyable();
    let owner = Rc::clone(session);
    folder.connect_clicked(move |folder| {
        let Some(last) = owner.report().ok().and_then(|report| report.recording.last) else {
            return;
        };
        let owner = Rc::clone(&owner);
        gtk::FileLauncher::new(Some(&gio::File::for_path(last.csv_path))).open_containing_folder(
            folder.root().and_downcast_ref::<gtk::Window>(),
            gio::Cancellable::NONE,
            move |result| {
                if let Err(error) = result {
                    *owner.recording_notice.borrow_mut() =
                        trf("無法開啟資料夾：{0}", &[&error.message()]);
                    owner.notify();
                }
            },
        );
    });

    let show_last = move |last: &Last| {
        summary.set_text(&detail(last.game.as_deref(), last.samples, last.truncated));
        duration.set_text(&clock(last.duration_ms));
        native.set_text(&number(last.native_fps.mean_of_samples, "FPS"));
        output.set_text(&number(last.output_fps.mean_of_samples, "FPS"));
        p95.set_text(&number(last.frame_time.p95_ms_approx, "ms"));
        let problems: Vec<&str> = [&last.error, &last.summary_error]
            .into_iter()
            .filter_map(Option::as_deref)
            .collect();
        summary_row.note(&problems.join("\n"), true);
        file_row.note(&last.csv_path, false);
    };
    let last_group = last.parent();
    session.watch_page(move |session| {
        let report = session.report();
        let recording = report.as_ref().ok().map(|report| &report.recording);
        let current = recording.and_then(|r| r.current.as_ref().filter(|_| r.active));
        let saving = recording.is_some_and(|r| r.saving);
        let stoppable = recording.is_none_or(|r| r.active);
        state.set_text(&match (recording, current) {
            (None, _) => tr("狀態未知").into(),
            (_, Some(current)) => clock(current.elapsed_ms),
            _ if saving => tr("正在儲存…").into(),
            _ => tr("未在錄製").into(),
        });
        let notice = session.recording_notice.borrow();
        let problem = Some(notice.as_str())
            .filter(|notice| !notice.is_empty())
            .or(report.as_ref().err().map(String::as_str))
            .or(current.and_then(|current| current.error.as_deref()));
        let text = match (problem, current) {
            (Some(problem), _) => problem.into(),
            (None, Some(now)) => detail(now.game.as_deref(), now.samples, now.truncated),
            _ => tr("每秒記錄一次目前遊戲的 FPS 與影格時間，遊戲結束時自動停止。").into(),
        };
        widgets::set_message(&info, &text, problem.is_some());
        toggle.set_label(if stoppable {
            tr("停止")
        } else {
            tr("開始錄製")
        });
        toggle.set_sensitive(!saving && !session.recording_busy.get());
        let last = recording
            .and_then(|r| r.last.as_ref())
            .filter(|_| !stoppable && !saving);
        if let Some(group) = &last_group {
            group.set_visible(last.is_some());
        }
        if let Some(last) = last {
            show_last(last);
        }
    });
    page
}

#[cfg(test)]
mod tests {
    use super::{clock, detail, number};

    #[test]
    fn describes_a_recording() {
        assert_eq!(clock(3_725_999), "62:05");
        assert_eq!(detail(Some("game"), 3, true), "game · 3 筆 · 已達筆數上限");
        assert_eq!(detail(None, 0, false), "0 筆");
        assert_eq!(number(Some(59.94), "FPS"), "59.9 FPS");
        assert_eq!(number(None, "ms"), "--");
    }
}
