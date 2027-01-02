//! Which process the HUD follows, and the layouts saved for particular games.

use super::{
    session::Session,
    widgets::{self, Row, label},
};
use crate::i18n::{tr, trf};
use crate::{
    config::{BlacklistEntry, Config},
    profiles::{Profile, ProfileStore},
};
use gtk::{Box as GtkBox, Entry, Orientation, accessible::Property, prelude::*};
use std::rc::Rc;

pub fn build(session: &Rc<Session>) -> GtkBox {
    let page = widgets::page();
    let config = session.draft();

    let detection = widgets::section(&page, tr("偵測"));
    let title = tr("自動偵測遊戲");
    let owner = Rc::clone(session);
    let auto = widgets::switch(title, config.auto_detect, move |on| {
        owner.edit(|config| config.auto_detect = on);
    });
    widgets::row(&detection, title, &auto);
    let owner = Rc::clone(session);
    let target = widgets::entry(&config.target, "game.exe", move |text| {
        owner.edit(|config| config.target = text.trim().into());
    });
    let target = widgets::row(&detection, tr("遊戲執行檔"), &target);
    let current = label("", "value");
    current.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    let current_row = widgets::row(&detection, tr("目前遊戲"), &current);

    let excluded = widgets::section(&page, tr("排除的程式"));
    let excluded_group = excluded.parent();
    fill_excluded(&excluded, session);

    profiles(&page, session);

    session.watch_page(move |session| {
        let auto = session.draft().auto_detect;
        target.root.set_visible(!auto);
        if let Some(group) = &excluded_group {
            group.set_visible(auto);
        }
        show_current(session, &current, &current_row);
    });
    page
}

fn show_current(session: &Session, current: &gtk::Label, row: &Row) {
    let report = session.report();
    let game = report.as_ref().ok().and_then(|report| report.game());
    current.set_text(game.map_or(tr("未偵測到"), |(name, _)| name));
    widgets::set_class(current, "muted", game.is_none());
    match &report {
        _ if game.is_some() => row.note("", false),
        Err(error) => row.note(error, true),
        Ok(_) if session.running() == Some(false) => {
            row.note(tr("面板尚未啟動，套用或預覽後會開始偵測。"), false);
        }
        // Says what to do about it, as the HUD's diagnostics do.
        Ok(report) => row.note(report.row("process").map_or("", |row| &row.text), false),
    }
}

// ---- Excluded programs ---------------------------------------------------------------------

fn fill_excluded(card: &GtkBox, session: &Rc<Session>) {
    while let Some(child) = card.first_child() {
        card.remove(&child);
    }
    let entries = session.draft().blacklist;
    for (index, program) in entries.iter().enumerate() {
        let line = GtkBox::new(Orientation::Horizontal, 8);
        line.set_hexpand(true);
        let owner = Rc::clone(session);
        let name = widgets::entry(&program.name, tr("執行檔名稱"), move |text| {
            owner.edit(|config| config.blacklist[index].name = text.trim().into());
        });
        name.update_property(&[Property::Label(tr("執行檔名稱"))]);
        line.append(&name);
        let owner = Rc::clone(session);
        line.append(&widgets::switch(
            tr("排除此程式"),
            program.enabled,
            move |on| owner.edit(|config| config.blacklist[index].enabled = on),
        ));
        let remove = widgets::button(tr("移除"), "quiet");
        let (owner, list) = (Rc::clone(session), card.downgrade());
        remove.connect_clicked(move |_| {
            owner.edit(|config| {
                config.blacklist.remove(index);
            });
            if let Some(list) = list.upgrade() {
                fill_excluded(&list, &owner);
            }
        });
        line.append(&remove);
        widgets::row(card, "", &line);
    }
    let add = widgets::button(tr("新增"), "tinted");
    let (owner, list) = (Rc::clone(session), card.downgrade());
    add.connect_clicked(move |_| {
        owner.edit(|config| {
            config.blacklist.push(BlacklistEntry {
                name: String::new(),
                enabled: true,
            });
        });
        if let Some(list) = list.upgrade() {
            fill_excluded(&list, &owner);
            // row > line > controls > entry, in the last row before the button's.
            if let Some(name) = list
                .last_child()
                .and_then(|add| add.prev_sibling())
                .and_then(|row| row.first_child())
                .and_then(|line| line.first_child())
                .and_then(|controls| controls.first_child())
            {
                name.grab_focus();
            }
        }
    });
    let title = if entries.is_empty() {
        tr("沒有排除的程式")
    } else {
        tr("其他程式")
    };
    widgets::row(card, title, &add);
}

// ---- Game profiles -------------------------------------------------------------------------

fn selector_text(steam_app_id: u32, executable: &str) -> String {
    let mut parts = Vec::new();
    if steam_app_id != 0 {
        parts.push(format!("steam:{steam_app_id}"));
    }
    if !executable.is_empty() {
        parts.push(format!("exe:{executable}"));
    }
    parts.join(" · ")
}

/// `steam:1234` or `exe:name`, the same selectors `--profiles save` takes.
fn parse_selector(text: &str) -> Result<(u32, String), String> {
    let bad = || tr("對應遊戲格式應為 steam:APPID（非零）或 exe:執行檔名稱").to_string();
    match text.trim().split_once(':').ok_or_else(bad)? {
        ("steam", id) => match id.trim().parse::<u32>() {
            Ok(id) if id != 0 => Ok((id, String::new())),
            _ => Err(bad()),
        },
        ("exe", exe) if !exe.trim().is_empty() => Ok((0, exe.trim().to_string())),
        _ => Err(bad()),
    }
}

/// A profile stores the settings on disk, never this window's unapplied edits.
fn save_profile(name: &str, steam_app_id: u32, executable: &str) -> Result<(), String> {
    let config = Config::load().map_err(|e| trf("無法讀取設定：{0}", &[&e]))?;
    ProfileStore::open_default()
        .and_then(|store| store.upsert_from_config(name, steam_app_id, executable, &config))
        .map(|_| ())
        .map_err(|e| trf("無法儲存設定檔：{0}", &[&e]))
}

struct ProfilesUi {
    list: GtkBox,
    name: Entry,
    selector: Entry,
    form: Row,
}

impl ProfilesUi {
    /// Shows the outcome of an action and the profiles as they are now.
    fn finish(self: &Rc<Self>, session: &Rc<Session>, result: Result<(), String>) {
        let result = result.and(self.fill(session));
        self.form
            .note(result.as_ref().err().map_or("", String::as_str), true);
    }

    fn fill(self: &Rc<Self>, session: &Rc<Session>) -> Result<(), String> {
        while let Some(child) = self.list.first_child() {
            self.list.remove(&child);
        }
        let store = ProfileStore::open_default().map_err(|e| trf("無法讀取設定檔：{0}", &[&e]))?;
        for profile in store.list() {
            self.add(session, profile);
        }
        self.list.set_visible(self.list.first_child().is_some());
        Ok(())
    }

    fn add(self: &Rc<Self>, session: &Rc<Session>, profile: Profile) {
        let controls = GtkBox::new(Orientation::Horizontal, 8);
        let game = label(
            &selector_text(profile.steam_app_id, &profile.executable),
            "muted",
        );
        game.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        controls.append(&game);
        let name = profile.name.clone();
        let (ui, owner) = (Rc::downgrade(self), Rc::clone(session));
        let overwrite = widgets::confirm_button(tr("覆寫"), move || {
            if let Some(ui) = ui.upgrade() {
                let result = if owner.dirty() {
                    Err(tr("請先套用變更，再儲存設定檔。").into())
                } else {
                    save_profile(&profile.name, profile.steam_app_id, &profile.executable)
                };
                ui.finish(&owner, result);
            }
        });
        overwrite.set_tooltip_text(Some(tr("以目前已套用的設定覆寫")));
        controls.append(&overwrite);
        let title = name.clone();
        let (ui, owner) = (Rc::downgrade(self), Rc::clone(session));
        controls.append(&widgets::confirm_button(tr("移除"), move || {
            if let Some(ui) = ui.upgrade() {
                let result = ProfileStore::open_default()
                    .and_then(|store| store.remove(&name))
                    .map(|_| ())
                    .map_err(|e| trf("無法移除設定檔：{0}", &[&e]));
                ui.finish(&owner, result);
            }
        }));
        widgets::row(&self.list, &title, &controls);
    }
}

fn profiles(page: &GtkBox, session: &Rc<Session>) {
    let card = widgets::section(page, tr("遊戲設定檔"));
    let list = GtkBox::new(Orientation::Vertical, 0);
    list.add_css_class("rows");
    card.append(&list);

    let fields = GtkBox::new(Orientation::Horizontal, 8);
    fields.set_hexpand(true);
    let name = widgets::entry("", tr("新設定檔名稱"), |_| ());
    name.update_property(&[Property::Label(tr("設定檔名稱"))]);
    let selector = widgets::entry("", tr("steam:1234 或 exe:game"), |_| ());
    selector.update_property(&[Property::Label(tr("對應遊戲（steam:APPID 或 exe:名稱）"))]);
    let current = widgets::button(tr("目前遊戲"), "quiet");
    let save = widgets::button(tr("儲存"), "tinted");
    fields.append(&name);
    fields.append(&selector);
    fields.append(&current);
    fields.append(&save);
    let form = widgets::row(&card, "", &fields);
    let ui = Rc::new(ProfilesUi {
        list,
        name,
        selector,
        form,
    });
    let first = ui.fill(session);
    ui.finish(session, first);

    let (form, owner) = (Rc::clone(&ui), Rc::clone(session));
    current.connect_clicked(move |_| {
        if let Some((name, steam_app_id)) = owner.report().ok().as_ref().and_then(|r| r.game()) {
            form.selector.set_text(&if steam_app_id != 0 {
                format!("steam:{steam_app_id}")
            } else {
                format!("exe:{name}")
            });
            if form.name.text().is_empty() {
                let title = name.strip_suffix(".exe").unwrap_or(name);
                form.name.set_text(title);
            }
        }
    });
    let (form, owner) = (Rc::clone(&ui), Rc::clone(session));
    save.connect_clicked(move |_| {
        let result = parse_selector(&form.selector.text())
            .and_then(|(id, executable)| save_profile(form.name.text().trim(), id, &executable));
        if result.is_ok() {
            form.name.set_text("");
            form.selector.set_text("");
        }
        form.finish(&owner, result);
    });

    // The form is usable once it is filled in and there is an applied state to store.
    let sync = {
        let ui = Rc::clone(&ui);
        move |session: &Rc<Session>| {
            let filled = !ui.name.text().trim().is_empty() && !ui.selector.text().is_empty();
            save.set_sensitive(filled && !session.dirty());
            save.set_tooltip_text(
                session
                    .dirty()
                    .then_some(tr("請先套用變更，再儲存設定檔。")),
            );
            let game = session.report().is_ok_and(|report| report.game().is_some());
            current.set_visible(game && ui.selector.text().is_empty());
        }
    };
    let sync = Rc::new(sync);
    for field in [&ui.name, &ui.selector] {
        let (sync, owner) = (Rc::clone(&sync), Rc::clone(session));
        field.connect_changed(move |_| sync(&owner));
    }
    session.watch_page(move |session| sync(session));
}

#[cfg(test)]
mod tests {
    use super::{parse_selector, selector_text};

    #[test]
    fn selectors_read_back_what_they_show() {
        for (id, exe) in [(1234, ""), (0, "game.exe")] {
            let text = selector_text(id, exe);
            assert_eq!(parse_selector(&text), Ok((id, exe.to_string())));
        }
        for bad in ["", "game.exe", "steam:0", "steam:x", "exe: ", "other:1"] {
            assert!(parse_selector(bad).is_err(), "{bad}");
        }
    }
}
