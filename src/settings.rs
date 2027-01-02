//! The standalone settings app: the counterpart of the DMS dashboard for every other desktop.

mod appearance;
mod games;
mod metrics;
mod recording;
mod session;
mod sources;
mod theme;
mod widgets;

use crate::config::Config;
use crate::i18n::tr;
use gtk::{
    Application, ApplicationWindow, Box as GtkBox, Button, Label, Orientation, ScrolledWindow,
    Stack, StackSwitcher, glib, prelude::*,
};
use session::Session;
use std::{cell::RefCell, rc::Rc, time::Duration};
use widgets::{button, clamp, label};

type Page = fn(&Rc<Session>) -> GtkBox;
const PAGES: [(&str, &str, Page); 5] = [
    ("metrics", "指標", metrics::build),
    ("appearance", "外觀", appearance::build),
    ("games", "分頁|遊戲", games::build),
    ("sources", "資料來源", sources::build),
    ("recording", "錄製", recording::build),
];
/// The pages that show what the HUD is doing right now.
const LIVE_PAGES: [&str; 3] = ["games", "sources", "recording"];
const POLL: Duration = Duration::from_secs(2);

pub fn open(app: &Application) {
    theme::install();
    gtk::Window::set_default_icon_name("vitals-monitor");
    let window = ApplicationWindow::new(app);
    window.set_title(Some("Vitals Monitor"));
    window.set_widget_name("vitals-monitor-settings");
    window.set_default_size(680, 720);
    window.add_css_class("settings");
    let titlebar = gtk::HeaderBar::new();
    window.set_titlebar(Some(&titlebar));
    load(app, &window, &titlebar);
    window.present();
}

/// Fills the window, or explains why the settings cannot be edited. Starting from defaults
/// instead would show a layout that is not the user's.
fn load(app: &Application, window: &ApplicationWindow, titlebar: &gtk::HeaderBar) {
    match Config::load() {
        Ok(config) => {
            crate::i18n::set(&config.language);
            let session = Session::new(config);
            let master = master_switch(&session);
            titlebar.pack_start(&master);
            window.set_child(Some(&editor(window, &session)));
            translate_on_change(window, titlebar, &session, master);
            app.connect_shutdown(move |_| session.abandon_preview());
        }
        Err(error) => {
            let problem = GtkBox::new(Orientation::Vertical, 12);
            problem.set_valign(gtk::Align::Center);
            problem.set_halign(gtk::Align::Center);
            problem.add_css_class("page");
            problem.append(
                &Label::builder()
                    .label(tr("無法載入設定"))
                    .css_classes(["state"])
                    .build(),
            );
            let reason = Label::new(Some(&error.to_string()));
            reason.set_wrap(true);
            reason.add_css_class("muted");
            problem.append(&reason);
            let retry = button(tr("重試"), "tinted");
            retry.set_halign(gtk::Align::Center);
            let (app, weak, titlebar) = (app.clone(), window.downgrade(), titlebar.clone());
            retry.connect_clicked(move |_| {
                if let Some(window) = weak.upgrade() {
                    load(&app, &window, &titlebar);
                }
            });
            problem.append(&retry);
            window.set_child(Some(&problem));
        }
    }
}

/// Every label is set once, so a newly saved language rebuilds the window around the session.
fn translate_on_change(
    window: &ApplicationWindow,
    titlebar: &gtk::HeaderBar,
    session: &Rc<Session>,
    master: GtkBox,
) {
    let shown = RefCell::new(session.saved_language());
    let master = RefCell::new(master);
    let (window, titlebar) = (window.downgrade(), titlebar.downgrade());
    session.watch(move |session| {
        let language = session.saved_language();
        if *shown.borrow() == language {
            return;
        }
        shown.replace(language.clone());
        crate::i18n::set(&language);
        let (window, titlebar) = (window.clone(), titlebar.clone());
        let (session, old) = (Rc::clone(session), master.borrow().clone());
        // Not from within the session's own notification.
        glib::idle_add_local_once(move || {
            let (Some(window), Some(titlebar)) = (window.upgrade(), titlebar.upgrade()) else {
                return;
            };
            titlebar.remove(&old);
            session.unwatch();
            let master = master_switch(&session);
            titlebar.pack_start(&master);
            window.set_child(Some(&editor(&window, &session)));
            translate_on_change(&window, &titlebar, &session, master);
            session.notify();
            session.poll();
        });
    });
}

fn master_switch(session: &Rc<Session>) -> GtkBox {
    let group = GtkBox::new(Orientation::Horizontal, 8);
    group.add_css_class("master");
    group.append(&label(tr("遊戲內面板"), "title"));
    let owner = Rc::clone(session);
    let toggle = widgets::switch(
        tr("啟用遊戲內面板"),
        session.draft().overlay,
        move |on| {
            owner.edit(|config| config.overlay = on);
        },
    );
    group.append(&toggle);
    // Discarding the draft or another editor's change can move it.
    session.watch(move |session| {
        let on = session.draft().overlay;
        if toggle.is_active() != on {
            toggle.set_active(on);
        }
    });
    group
}

fn editor(window: &ApplicationWindow, session: &Rc<Session>) -> GtkBox {
    let stack = Stack::new();
    stack.set_vexpand(true);
    stack.set_transition_type(gtk::StackTransitionType::Crossfade);
    stack.set_transition_duration(120);
    let views = PAGES.map(|(name, title, _)| {
        let scroll = ScrolledWindow::new();
        scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        stack.add_titled(&scroll, Some(name), tr(title));
        scroll
    });
    session.build_pages(move |session| {
        for (scroll, (_, _, build)) in views.iter().zip(PAGES) {
            let position = scroll.vadjustment().value();
            scroll.set_child(Some(&clamp(&build(session))));
            // Once the new page has its height.
            let scroll = scroll.downgrade();
            glib::idle_add_local_once(move || {
                if let Some(scroll) = scroll.upgrade() {
                    scroll.vadjustment().set_value(position);
                }
            });
        }
    });

    let shown = session.page.borrow().clone();
    if !shown.is_empty() {
        stack.set_visible_child_name(&shown);
    }
    let owner = Rc::clone(session);
    stack.connect_visible_child_name_notify(move |stack| {
        if let Some(name) = stack.visible_child_name() {
            owner.page.replace(name.into());
        }
    });

    let tabs = StackSwitcher::new();
    tabs.set_stack(Some(&stack));
    tabs.add_css_class("tabs");
    let root = GtkBox::new(Orientation::Vertical, 0);
    root.append(&clamp(&tabs));
    root.append(&stack);
    root.append(&footer(session, &stack));
    poll_while_visible(window, &stack, session);
    root
}

fn footer(session: &Rc<Session>, stack: &Stack) -> GtkBox {
    let bar = GtkBox::new(Orientation::Horizontal, 8);
    bar.add_css_class("footer");
    let status = label("", "muted");
    status.set_hexpand(true);
    status.set_wrap(true);
    status.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    status.set_lines(3);
    status.set_ellipsize(gtk::pango::EllipsizeMode::End);
    bar.append(&status);
    let action = |text: &str, class: &str, run: fn(&Rc<Session>)| -> Button {
        let button = button(text, class);
        let (owner, stack) = (Rc::clone(session), stack.downgrade());
        button.connect_clicked(move |_| {
            let config = owner.draft();
            if !config.auto_detect && config.target.is_empty() {
                // Neither request can succeed; show the field that is missing.
                if let Some(stack) = stack.upgrade() {
                    stack.set_visible_child_name("games");
                }
            }
            run(&owner);
        });
        bar.append(&button);
        button
    };
    let discard = button(tr("捨棄變更"), "quiet");
    let owner = Rc::clone(session);
    discard.connect_clicked(move |_| owner.discard());
    bar.append(&discard);
    let close = button(tr("關閉預覽"), "quiet");
    let owner = Rc::clone(session);
    close.connect_clicked(move |_| owner.stop_preview());
    bar.append(&close);
    let preview = action(tr("預覽"), "tinted", Session::preview);
    let apply = action(tr("套用"), "primary", Session::apply);

    session.watch(move |session| {
        let (busy, dirty) = (session.busy(), session.dirty());
        let notice = session.notice();
        let failed = notice.as_ref().is_some_and(|(_, failed)| *failed);
        let text = match &notice {
            _ if busy => tr("處理中…"),
            Some((text, _)) => text,
            None if session.previewing() && dirty => tr("預覽中，尚未儲存"),
            None if session.previewing() => tr("預覽中"),
            None if dirty => tr("有未套用的變更"),
            None if session.stopped() => tr("面板已啟用，但尚未執行"),
            None => "",
        };
        status.set_text(text);
        status.set_tooltip_text(failed.then_some(text));
        widgets::set_class(&status, "warn", failed);
        discard.set_visible(dirty && !busy);
        close.set_visible(session.previewing());
        close.set_sensitive(!busy);
        preview.set_label(if session.previewing() {
            tr("更新預覽")
        } else {
            tr("預覽")
        });
        preview.set_sensitive(!busy);
        // Applying starts the service, so with nothing to save that is what is left to do.
        let start = session.stopped() && !dirty;
        apply.set_label(if start { tr("啟動") } else { tr("套用") });
        apply.set_sensitive(!busy && (dirty || start));
    });
    clamp(&bar)
}

/// Each poll runs a process, so only do it while a page that needs it can be seen.
fn poll_while_visible(window: &ApplicationWindow, stack: &Stack, session: &Rc<Session>) {
    let visible = |window: &ApplicationWindow, stack: &Stack| {
        window.is_visible()
            && !window.is_suspended()
            && stack
                .visible_child_name()
                .is_some_and(|name| LIVE_PAGES.contains(&name.as_str()))
    };
    let (weak, owner) = (window.downgrade(), Rc::clone(session));
    stack.connect_visible_child_name_notify(move |stack| {
        if weak.upgrade().is_some_and(|window| visible(&window, stack)) {
            owner.poll();
        }
    });
    let (window, stack, session) = (window.downgrade(), stack.downgrade(), Rc::clone(session));
    glib::timeout_add_local(POLL, move || {
        let (Some(window), Some(stack)) = (window.upgrade(), stack.upgrade()) else {
            return glib::ControlFlow::Break;
        };
        if visible(&window, &stack) {
            session.poll();
        }
        glib::ControlFlow::Continue
    });
}
