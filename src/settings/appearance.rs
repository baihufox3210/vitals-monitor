//! Where the HUD sits, when it shows, and its stylesheet.

use super::{
    session::{Session, run},
    widgets::{self, label},
};
use crate::i18n::tr;
use crate::{
    config::{Config, Style},
    i18n::LANGUAGES,
    service,
};
use gtk::{
    Box as GtkBox, DropDown, Orientation, ScrolledWindow, Switch, TextView, ToggleButton,
    accessible::Property, glib, prelude::*,
};
use std::{cell::Cell, ffi::OsStr, rc::Rc};

pub fn build(session: &Rc<Session>) -> GtkBox {
    let page = widgets::page();
    let config = session.draft();

    let layout = widgets::section(&page, tr("版面"));
    let look = choices(session, &Style::ALL, config.style, |config, style| {
        config.style = style
    });
    widgets::row(&layout, tr("風格"), &look);
    let corners = [(0, "左上"), (1, "右上"), (2, "左下"), (3, "右下")];
    let corner = choices(session, &corners, config.corner, |config, corner| {
        config.corner = corner;
    });
    widgets::row(&layout, tr("對齊角落"), &corner);
    let number = |title: &str, value: i32, range, change: fn(&mut Config, i32)| {
        let owner = Rc::clone(session);
        let spin = widgets::number(value, range, 1, move |value| {
            owner.edit(|config| change(config, value));
        });
        widgets::row(&layout, title, &spin)
    };
    let columns = number(tr("欄數"), config.columns as i32, (1, 3), |c, v| {
        c.columns = v as u32;
    });
    let width = number(tr("寬度"), config.width, (180, 1000), |c, v| c.width = v);
    number(tr("水平邊距"), config.x, (0, 500), |c, v| c.x = v);
    number(tr("垂直邊距"), config.y, (0, 500), |c, v| c.y = v);
    // Only what the chosen style uses.
    session.watch_page(move |session| {
        let style = session.draft().style;
        columns.root.set_visible(style.has_columns());
        width.root.set_visible(style.has_width());
    });

    let display = widgets::section(&page, tr("顯示"));
    let title = tr("僅在遊戲運行時顯示");
    let owner = Rc::clone(session);
    let auto_show = widgets::switch(title, config.auto_show, move |on| {
        owner.edit(|config| config.auto_show = on);
    });
    widgets::row(&display, title, &auto_show);
    let title = tr("滑鼠移入時自動隱藏");
    let owner = Rc::clone(session);
    let hover_hide = widgets::switch(title, config.hover_hide, move |on| {
        owner.edit(|config| config.hover_hide = on);
    });
    widgets::row(&display, title, &hover_hide);
    autostart(&display);
    let mut languages = vec![(String::new(), tr("跟隨系統"))];
    languages.extend(LANGUAGES.map(|(code, name)| (code.to_owned(), name)));
    language(&display, session, languages);

    let group = GtkBox::new(Orientation::Vertical, 6);
    group.append(&label(tr("自訂 CSS"), "group-title"));
    let css = TextView::new();
    css.set_monospace(true);
    css.set_wrap_mode(gtk::WrapMode::WordChar);
    css.update_property(&[Property::Label(tr("自訂 GTK CSS"))]);
    // Tab moves on to the buttons, as everywhere else in the window.
    css.set_accepts_tab(false);
    let buffer = css.buffer();
    buffer.set_text(&config.css);
    let owner = Rc::clone(session);
    buffer.connect_changed(move |buffer| {
        let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), true);
        owner.edit(|config| config.css = text.into());
    });
    let editor = ScrolledWindow::new();
    editor.set_min_content_height(160);
    editor.set_child(Some(&css));
    editor.add_css_class("editor");
    group.append(&editor);
    group.append(&label(
        tr("例如 .hud .metric-value { color: #f1f5fa; }"),
        "note",
    ));
    page.append(&group);
    page
}

/// Takes effect with Apply, like the rest of the page.
fn language(card: &GtkBox, session: &Rc<Session>, languages: Vec<(String, &'static str)>) {
    let names: Vec<&str> = languages.iter().map(|(_, name)| *name).collect();
    let choice = DropDown::from_strings(&names);
    choice.set_valign(gtk::Align::Center);
    choice.update_property(&[Property::Label(tr("介面語言"))]);
    let current = session.draft().language;
    let selected = languages.iter().position(|(code, _)| *code == current);
    choice.set_selected(selected.unwrap_or(0) as u32);
    let owner = Rc::clone(session);
    choice.connect_selected_notify(move |choice| {
        if let Some((code, _)) = languages.get(choice.selected() as usize) {
            owner.edit(|config| config.language.clone_from(code));
        }
    });
    widgets::row(card, tr("介面語言"), &choice);
}

/// One button per option, of which exactly one is pressed.
fn choices<T: Copy + PartialEq + 'static>(
    session: &Rc<Session>,
    options: &[(T, &'static str)],
    current: T,
    change: fn(&mut Config, T),
) -> GtkBox {
    let choices = GtkBox::new(Orientation::Horizontal, 0);
    choices.add_css_class("linked");
    choices.set_valign(gtk::Align::Center);
    let mut first = None::<ToggleButton>;
    for &(value, name) in options {
        let choice = ToggleButton::with_label(tr(name));
        choice.add_css_class("choice");
        choice.set_group(first.as_ref());
        choice.set_active(value == current);
        let owner = Rc::clone(session);
        choice.connect_toggled(move |choice| {
            if choice.is_active() {
                owner.edit(|config| change(config, value));
            }
        });
        choices.append(&choice);
        first.get_or_insert(choice);
    }
    choices
}

async fn systemctl(args: &[&str]) -> Result<String, String> {
    let mut argv = vec![OsStr::new("systemctl"), OsStr::new("--user")];
    argv.extend(args.iter().map(OsStr::new));
    run(&argv).await
}

/// The unit's state, or `None` when it cannot start the HUD at login here.
async fn unit_enabled() -> Option<bool> {
    // The unit belongs to this target, so a desktop that never reaches it never starts the HUD.
    systemctl(&["is-active", "graphical-session.target"])
        .await
        .ok()?;
    let state = systemctl(&["show", "--property=UnitFileState", "--value", service::UNIT])
        .await
        .ok()?;
    match state.trim() {
        "enabled" | "enabled-runtime" => Some(true),
        "disabled" => Some(false),
        _ => None,
    }
}

/// Unlike the rest of the page this takes effect at once: it is a systemd setting, not one of
/// the HUD's.
fn autostart(card: &GtkBox) {
    let toggle = Switch::new();
    toggle.set_valign(gtk::Align::Center);
    toggle.set_sensitive(false);
    let row = widgets::row(card, tr("登入時自動啟動"), &toggle);
    // What systemd last said, so that showing it in the switch is not taken for a request.
    let known = Rc::new(Cell::new(None::<bool>));
    let (state, note) = (Rc::clone(&known), row.clone());
    toggle.connect_active_notify(move |toggle| {
        let on = toggle.is_active();
        if state.get().is_none_or(|known| known == on) {
            return;
        }
        toggle.set_sensitive(false);
        let (toggle, state, note) = (toggle.clone(), Rc::clone(&state), note.clone());
        glib::spawn_future_local(async move {
            let verb = if on { "enable" } else { "disable" };
            match systemctl(&[verb, service::UNIT]).await {
                Ok(_) => {
                    state.set(Some(on));
                    note.note("", false);
                }
                Err(error) => {
                    toggle.set_active(!on);
                    note.note(&error, true);
                }
            }
            toggle.set_sensitive(true);
        });
    });
    glib::spawn_future_local(async move {
        let enabled = unit_enabled().await;
        known.set(enabled);
        if let Some(on) = enabled {
            toggle.set_active(on);
            toggle.set_sensitive(true);
        } else {
            toggle.set_visible(false);
            row.copyable();
            row.note(
                tr("此桌面無法由 systemd 自動啟動面板。請在桌面的自動啟動設定中加入：\nvitals-monitor --hud"),
                false,
            );
        }
    });
}
