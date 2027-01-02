//! The GPU to read and where frame data comes from.

use super::{
    session::Session,
    widgets::{self, label},
};
use crate::i18n::{tr, trf};
use crate::{
    config::{Config, LOG_LIMIT_MAX},
    system::gpu_devices,
};
use gtk::{Box as GtkBox, DropDown, prelude::*};
use std::rc::Rc;

pub fn build(session: &Rc<Session>) -> GtkBox {
    let page = widgets::page();
    let config = session.draft();

    let hardware = widgets::section(&page, tr("硬體"));
    widgets::row(&hardware, "GPU", &gpu_picker(session, &config.gpu));

    let frames = widgets::section(&page, tr("影格資料"));
    let path = |title: &str, value: &str, placeholder: &str, change: fn(&mut Config, String)| {
        let owner = Rc::clone(session);
        let entry = widgets::entry(value, placeholder, move |text| {
            owner.edit(|config| change(config, text.trim().into()));
        });
        widgets::row(&frames, title, &entry)
    };
    let ngx = path(
        tr("NGX 日誌"),
        &config.timing_path,
        tr("frame_timing.txt 的路徑"),
        |config, text| config.timing_path = text,
    );
    let owner = Rc::clone(session);
    let limit = widgets::number(
        config.timing_log_limit_mb as i32,
        (0, LOG_LIMIT_MAX as i32),
        10,
        move |value| owner.edit(|config| config.timing_log_limit_mb = value as u32),
    );
    widgets::name_zero(&limit, tr("不限"));
    widgets::row(&frames, tr("日誌上限 (MB)"), &limit);
    let gnumon = path(
        "GNUMON CLI",
        &config.gnumon,
        tr("gnumon-cli 的路徑"),
        |config, text| config.gnumon = text,
    );
    let origin = label("", "muted");
    origin.set_wrap(true);
    origin.set_xalign(1.);
    origin.set_hexpand(true);
    let origin_row = widgets::row(&frames, tr("目前來源"), &origin);

    session.watch_page(move |session| {
        let report = session.report();
        let found = |name| report.as_ref().ok().and_then(|report| report.row(name));
        for (row, name) in [(&ngx, "ngx"), (&gnumon, "gnumon")] {
            let problem = found(name).filter(|found| found.level == "warn");
            row.note(problem.map_or("", |found| &found.text), true);
        }
        let text = match (found("frames"), &report) {
            (Some(row), _) => &row.text,
            (None, Err(error)) => error,
            (None, Ok(_)) => tr("面板尚未啟動"),
        };
        origin.set_text(text);
        origin_row.root.set_visible(session.running().is_some());
    });
    page
}

fn gpu_picker(session: &Rc<Session>, current: &str) -> DropDown {
    let mut ids = vec![String::new()];
    let mut names = vec![tr("自動").to_string()];
    for choice in gpu_devices() {
        names.push(format!("{} ({})", choice.name, choice.pci));
        ids.push(choice.id);
    }
    // A saved GPU that is not present now stays selectable, so merely opening this window and
    // applying never silently replaces it.
    let selected = ids.iter().position(|id| id == current).unwrap_or_else(|| {
        names.push(trf("未偵測到：{0}", &[&current]));
        ids.push(current.to_string());
        ids.len() - 1
    });
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let picker = DropDown::from_strings(&names);
    picker.set_valign(gtk::Align::Center);
    picker.set_selected(selected as u32);
    let owner = Rc::clone(session);
    picker.connect_selected_notify(move |picker| {
        if let Some(id) = ids.get(picker.selected() as usize) {
            owner.edit(|config| config.gpu.clone_from(id));
        }
    });
    picker
}
