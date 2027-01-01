use crate::{
    config::{Config, Metric, Tile},
    dms::stylesheet,
    overlay::Overlay,
    profiles::{ProfileStore, UpsertOutcome},
    recording::{RecordingStatus, RecordingSummary},
    status::{Level, RecordingReport, Row},
    system::gpu_devices,
};
use gtk::{
    Align, Application, ApplicationWindow, Box as GtkBox, Button, CheckButton, CssProvider,
    DropDown, Entry, FlowBox, Frame, Label, ListBox, ListBoxRow, Orientation, ScrolledWindow,
    SpinButton, TextView, gdk, glib, prelude::*,
};
use std::{cell::RefCell, collections::HashSet, rc::Rc, time::Duration};

const LOG_LIMIT_HELP: &str = "0 表示不清理。設定後，日誌在遊戲結束後若超過上限（至少 10 MB），只會保留最後約 10 MB，較早的影格紀錄無法復原。";
const THEME: &str = include_str!("theme.css");

fn label(text: &str, class: &str) -> Label {
    let label = Label::new(Some(text));
    label.set_xalign(0.);
    label.add_css_class(class);
    label
}

fn button(text: &str, class: &str) -> Button {
    let button = Button::with_label(text);
    button.add_css_class(class);
    button
}

fn field(group: &GtkBox, title: &str, widget: &impl IsA<gtk::Widget>) {
    let row = GtkBox::new(Orientation::Horizontal, 12);
    row.append(&label(title, "field-title"));
    widget.set_hexpand(true);
    row.append(widget);
    group.append(&row);
}

fn page(title: &str, description: &str) -> GtkBox {
    let box_ = GtkBox::new(Orientation::Vertical, 12);
    box_.add_css_class("page");
    box_.append(&label(title, "section-title"));
    let subtitle = label(description, "muted");
    subtitle.set_wrap(true);
    box_.append(&subtitle);
    box_
}

fn description(metric: Metric) -> &'static str {
    match metric {
        Metric::Fps => "原生渲染與輸出影格率",
        Metric::FrameStats => "P50、P95 與低點影格率穩定度",
        Metric::Dlss => "SR / FG GPU 耗時、倍率與內部解析度",
        Metric::FrameTime => "平均影格時間、尖峰與 30 秒波形",
        Metric::Gpu => "使用率、溫度、時脈、功耗與風扇轉速",
        Metric::Vram => "顯示記憶體用量與記憶體時脈",
        Metric::Cpu => "使用率、溫度與最高核心時脈",
        Metric::Ram => "系統與 Swap 記憶體用量",
        Metric::GameProc => "遊戲程序 CPU、記憶體、執行緒與執行時間",
        Metric::Disk => "遊戲程序磁碟讀寫速率與 NVMe 溫度",
        Metric::Network => "實體網路卡即時下載與上傳速率",
    }
}

fn field_label(metric: Metric, id: &str) -> &str {
    metric
        .field_defs()
        .iter()
        .find(|&&(k, _)| k == id)
        .map_or(id, |&(_, name)| name)
}

fn drop_index(source: usize, target: usize, after: bool, count: usize) -> Option<usize> {
    if source >= count || target >= count {
        return None;
    }
    let slot = target + usize::from(after);
    Some(slot - usize::from(source < slot))
}

/// The rows of a list in order. GTK 4 containers expose children only as a sibling chain.
fn rows(list: &ListBox) -> Vec<ListBoxRow> {
    let mut rows = Vec::new();
    let mut child = list.first_child();
    while let Some(widget) = child {
        child = widget.next_sibling();
        if let Ok(row) = widget.downcast::<ListBoxRow>() {
            rows.push(row);
        }
    }
    rows
}

fn move_tile(
    list: &ListBox,
    tiles: &Rc<RefCell<Vec<Tile>>>,
    expanded: &Rc<RefCell<HashSet<Metric>>>,
    from: usize,
    to: usize,
    focus: bool,
) {
    if from != to {
        let mut state = tiles.borrow_mut();
        let tile = state.remove(from);
        state.insert(to, tile);
        drop(state);
        tile_list(list, tiles, expanded);
    }
    if focus {
        // The rows were just rebuilt; focus the moved tile's grip once GTK has settled them, so
        // repeated arrow presses keep working.
        let list = list.downgrade();
        glib::idle_add_local_once(move || {
            // row > wrapper > content > grip
            if let Some(handle) = list
                .upgrade()
                .and_then(|list| list.row_at_index(to as i32))
                .and_then(|row| row.child())
                .and_then(|wrapper| wrapper.first_child())
                .and_then(|content| content.first_child())
            {
                handle.grab_focus();
            }
        });
    }
}

fn tile_list(
    list: &ListBox,
    tiles: &Rc<RefCell<Vec<Tile>>>,
    expanded: &Rc<RefCell<HashSet<Metric>>>,
) {
    while let Some(child) = list.first_child() {
        list.remove(&child);
    }
    for (index, tile) in tiles.borrow().iter().enumerate() {
        let row = ListBoxRow::new();
        row.set_activatable(false);
        row.set_selectable(false);
        row.add_css_class("tile-row");
        let wrapper = GtkBox::new(Orientation::Vertical, 4);
        row.set_child(Some(&wrapper));

        let content = GtkBox::new(Orientation::Horizontal, 12);
        wrapper.append(&content);

        let grip = GtkBox::new(Orientation::Horizontal, 0);
        grip.set_focusable(true);
        grip.add_css_class("grip");
        grip.set_tooltip_text(Some("拖曳重新排序，或聚焦後按方向鍵"));
        grip.set_cursor_from_name(Some("grab"));
        grip.update_property(&[gtk::accessible::Property::Label(&format!(
            "Reorder {}",
            tile.metric.title()
        ))]);
        let dots = gtk::DrawingArea::new();
        dots.set_content_width(16);
        dots.set_content_height(20);
        dots.set_draw_func(|widget, cr, width, height| {
            let color = widget.color();
            cr.set_source_rgba(
                f64::from(color.red()),
                f64::from(color.green()),
                f64::from(color.blue()),
                f64::from(color.alpha()),
            );
            let x = f64::from(width) / 2.;
            let y = f64::from(height) / 2.;
            for dx in [-2.6, 2.6] {
                for dy in [-5.2, 0., 5.2] {
                    cr.new_sub_path();
                    cr.arc(x + dx, y + dy, 1.35, 0., std::f64::consts::TAU);
                }
            }
            let _ = cr.fill();
        });
        grip.append(&dots);
        content.append(&grip);
        let words = GtkBox::new(Orientation::Vertical, 2);
        words.set_valign(Align::Center);
        words.set_hexpand(true);
        words.append(&label(tile.metric.title(), "tile-name"));
        words.append(&label(description(tile.metric), "tile-description"));
        content.append(&words);

        let enabled_count = tile.fields.iter().filter(|f| f.enabled).count();
        let total_count = tile.fields.len();
        let details_btn = button(&format!("細項 {enabled_count}/{total_count}"), "quiet");
        details_btn.set_valign(Align::Center);

        let toggle = gtk::Switch::new();
        toggle.set_valign(Align::Center);
        toggle.set_active(tile.enabled);
        toggle.update_property(&[gtk::accessible::Property::Label(&format!(
            "Show {}",
            tile.metric.title()
        ))]);
        let state = Rc::clone(tiles);
        toggle.connect_active_notify(move |toggle| {
            state.borrow_mut()[index].enabled = toggle.is_active()
        });
        content.append(&details_btn);
        content.append(&toggle);

        let fields_box = FlowBox::new();
        fields_box.set_selection_mode(gtk::SelectionMode::None);
        fields_box.set_max_children_per_line(4);
        fields_box.set_row_spacing(4);
        fields_box.set_column_spacing(10);
        fields_box.set_margin_start(34);
        fields_box.set_margin_bottom(6);
        let is_open = expanded.borrow().contains(&tile.metric);
        fields_box.set_visible(is_open);

        for (fi, f) in tile.fields.iter().enumerate() {
            let cb = check(field_label(tile.metric, &f.id), f.enabled);
            let state = Rc::clone(tiles);
            let btn_ref = details_btn.clone();
            cb.connect_toggled(move |cb| {
                let mut st = state.borrow_mut();
                if let Some(field) = st.get_mut(index).and_then(|t| t.fields.get_mut(fi)) {
                    field.enabled = cb.is_active();
                }
                if let Some(t) = st.get(index) {
                    let on = t.fields.iter().filter(|x| x.enabled).count();
                    btn_ref.set_label(&format!("細項 {on}/{}", t.fields.len()));
                }
            });
            fields_box.insert(&cb, -1);
        }
        wrapper.append(&fields_box);

        let exp_state = Rc::clone(expanded);
        let metric = tile.metric;
        let box_ref = fields_box.clone();
        details_btn.connect_clicked(move |_| {
            let mut set = exp_state.borrow_mut();
            let show = !set.contains(&metric);
            if show {
                set.insert(metric);
            } else {
                set.remove(&metric);
            }
            box_ref.set_visible(show);
        });

        let weak_list = list.downgrade();
        let state = Rc::clone(tiles);
        let exp = Rc::clone(expanded);
        let keys = gtk::EventControllerKey::new();
        keys.connect_key_pressed(move |_, key, _, _| {
            let count = state.borrow().len();
            let destination = match key {
                gdk::Key::Up => index.checked_sub(1),
                gdk::Key::Down => (index + 1 < count).then_some(index + 1),
                _ => return glib::Propagation::Proceed,
            };
            if let (Some(to), Some(list)) = (destination, weak_list.upgrade()) {
                move_tile(&list, &state, &exp, index, to, true);
            }
            glib::Propagation::Stop
        });
        grip.add_controller(keys);

        attach_drag(&grip, list, tiles, expanded, index);
        list.append(&row);
    }
}

fn attach_drag(
    grip: &GtkBox,
    list: &ListBox,
    tiles: &Rc<RefCell<Vec<Tile>>>,
    expanded: &Rc<RefCell<HashSet<Metric>>>,
    index: usize,
) {
    let gesture = gtk::GestureDrag::new();
    gesture.set_button(1);
    gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
    let origin = Rc::new(std::cell::Cell::new(None));
    let weak_list = list.downgrade();
    let weak_grip = grip.downgrade();
    let start = Rc::clone(&origin);
    gesture.connect_drag_begin(move |gesture, x, y| {
        if let (Some(grip), Some(list)) = (weak_grip.upgrade(), weak_list.upgrade()) {
            grip.grab_focus();
            start.set(
                grip.compute_point(&list, &gtk::graphene::Point::new(x as f32, y as f32))
                    .map(|point| point.y().round() as i32),
            );
            gesture.set_state(gtk::EventSequenceState::Claimed);
        }
    });
    let weak_list = list.downgrade();
    let start = Rc::clone(&origin);
    gesture.connect_drag_update(move |_, _, dy| {
        if let Some(list) = weak_list.upgrade() {
            let slot = start
                .get()
                .filter(|_| dy.abs() >= 4.)
                .and_then(|y| insertion_at(&list, y + dy.round() as i32));
            for row in rows(&list) {
                let side = slot
                    .filter(|(target, _)| row.index() as usize == *target)
                    .map(|(_, after)| after);
                mark_drop(&row, side);
            }
        }
    });
    let weak_list = list.downgrade();
    let state = Rc::clone(tiles);
    let exp = Rc::clone(expanded);
    gesture.connect_drag_end(move |_, _, dy| {
        let Some(list) = weak_list.upgrade() else {
            return;
        };
        clear_drop(&list);
        let count = state.borrow().len();
        if let Some((target, after)) = origin
            .take()
            .filter(|_| dy.abs() >= 4.)
            .and_then(|y| insertion_at(&list, y + dy.round() as i32))
            && let Some(to) = drop_index(index, target, after, count)
        {
            let state = Rc::clone(&state);
            let exp = Rc::clone(&exp);
            glib::idle_add_local_once(move || move_tile(&list, &state, &exp, index, to, true));
        }
    });
    let weak_list = list.downgrade();
    gesture.connect_cancel(move |_, _| {
        if let Some(list) = weak_list.upgrade() {
            clear_drop(&list);
        }
    });
    grip.add_controller(gesture);

    // A GtkBox does not take focus on click, so focus the grip on every primary press. The drag
    // gesture above is the one that claims the sequence; this one must not, or it would deny it.
    let click = gtk::GestureClick::new();
    click.set_button(1);
    click.set_propagation_phase(gtk::PropagationPhase::Capture);
    let weak_grip = grip.downgrade();
    click.connect_pressed(move |_, _, _, _| {
        if let Some(grip) = weak_grip.upgrade() {
            grip.grab_focus();
        }
    });
    grip.add_controller(click);
}

fn insertion_at(list: &ListBox, y: i32) -> Option<(usize, bool)> {
    let y = y.clamp(0, list.height().saturating_sub(1));
    if let Some(row) = list.row_at_y(y) {
        let bounds = row.compute_bounds(list)?;
        return Some((
            row.index() as usize,
            y >= bounds.y().round() as i32 + row.height() / 2,
        ));
    }
    if y <= 2 {
        return Some((0, false));
    }
    let row = rows(list).pop()?;
    Some((row.index() as usize, true))
}

fn clear_drop(list: &ListBox) {
    for row in rows(list) {
        mark_drop(&row, None);
    }
}

fn mark_drop(row: &ListBoxRow, after: Option<bool>) {
    for (class, side) in [("drop-before", false), ("drop-after", true)] {
        if after == Some(side) {
            row.add_css_class(class);
        } else {
            row.remove_css_class(class);
        }
    }
}

fn check(title: &str, active: bool) -> CheckButton {
    let check = CheckButton::with_label(title);
    check.set_active(active);
    check
}

fn number(value: i32, min: f64, max: f64) -> SpinButton {
    let widget = SpinButton::with_range(min, max, 1.);
    widget.set_value(value.into());
    widget
}

fn entry(value: &str) -> Entry {
    let entry = Entry::new();
    entry.set_width_chars(24);
    entry.set_text(value);
    entry
}

pub fn open(app: &Application) {
    let (config, error) = match Config::load() {
        Ok(config) => (config, None),
        Err(e) => (
            Config::default(),
            Some(format!("Could not load settings: {e}")),
        ),
    };
    let display = gdk::Display::default().expect("GTK display");
    gtk::style_context_add_provider_for_display(
        &display,
        &stylesheet(THEME).expect("built-in CSS"),
        600,
    );
    let custom = stylesheet(&config.css).ok();
    if let Some(provider) = &custom {
        gtk::style_context_add_provider_for_display(&display, provider, 800);
    }
    let active_css = Rc::new(RefCell::new(custom));
    let overlay = Overlay::new(app, config.clone());
    let overlay_for_diagnostics = overlay.clone();
    let overlay_for_recording = overlay.clone();
    if let Ok(hud) = &overlay {
        Overlay::configure(hud, config.clone());
    }

    let window = ApplicationWindow::new(app);
    window.set_title(Some("Vitals Monitor 設定"));
    window.set_widget_name("vitals-monitor-settings");
    window.set_default_size(790, 660);
    let titlebar = gtk::HeaderBar::new();
    titlebar.set_show_title_buttons(true);
    titlebar.add_css_class("window-bar");
    titlebar.set_title_widget(Some(&Label::new(Some("Vitals Monitor"))));
    window.set_titlebar(Some(&titlebar));
    window.add_css_class("settings");
    let root = GtkBox::new(Orientation::Vertical, 0);
    window.set_child(Some(&root));

    let workspace = GtkBox::new(Orientation::Horizontal, 0);
    workspace.set_vexpand(true);
    root.append(&workspace);
    let sidebar = GtkBox::new(Orientation::Vertical, 16);
    sidebar.add_css_class("sidebar");
    sidebar.set_width_request(158);
    workspace.append(&sidebar);
    sidebar.append(&label("設定", "nav-heading"));
    let stack = gtk::Stack::new();
    stack.set_vexpand(true);
    let navigation = gtk::StackSidebar::new();
    navigation.set_stack(&stack);
    navigation.add_css_class("navigation");
    navigation.set_vexpand(true);
    sidebar.append(&navigation);
    let preview = button("預覽面板", "quiet");
    preview.set_sensitive(overlay.is_ok());

    let detail = GtkBox::new(Orientation::Vertical, 0);
    detail.set_halign(Align::Center);
    detail.set_hexpand(true);
    detail.set_width_request(560);
    detail.append(&stack);
    workspace.append(&detail);

    let layout = page(
        "面板配置",
        "拖曳左側把手即可排序。展開「細項」可勾選要顯示的子項目，或用開關切換整組。",
    );
    let list = ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::None);
    list.add_css_class("tile-list");
    let tiles = Rc::new(RefCell::new(config.tiles.clone()));
    let expanded = Rc::new(RefCell::new(HashSet::new()));
    tile_list(&list, &tiles, &expanded);
    layout.append(&list);
    let columns = number(config.columns as i32, 1., 3.);
    let width = number(config.width, 180., 1000.);
    let x = number(config.x, 0., 500.);
    let y = number(config.y, 0., 500.);
    let corner = DropDown::from_strings(&["左上", "右上", "左下", "右下"]);
    corner.set_selected(config.corner);
    layout.append(&label("位置與尺寸", "group-title"));
    let positions = GtkBox::new(Orientation::Horizontal, 12);
    positions.set_homogeneous(true);
    for (text, spin) in [("欄數", &columns), ("寬度", &width), ("X", &x), ("Y", &y)] {
        let column = GtkBox::new(Orientation::Vertical, 4);
        column.set_hexpand(true);
        column.append(&label(text, "muted"));
        column.append(spin);
        positions.append(&column);
    }
    layout.append(&positions);
    field(&layout, "對齊角落", &corner);

    let style = page(
        "自訂樣式",
        "用 GTK CSS 調整遊戲內面板。可從 .hud、.metric 或 .chart 開始。",
    );
    let css = TextView::new();
    css.set_monospace(true);
    css.set_wrap_mode(gtk::WrapMode::WordChar);
    let buffer = css.buffer();
    buffer.set_text(&config.css);
    let editor = ScrolledWindow::new();
    editor.set_min_content_height(200);
    editor.set_child(Some(&css));
    let frame = Frame::new(None);
    frame.add_css_class("editor");
    frame.set_child(Some(&editor));
    frame.set_vexpand(true);
    style.append(&frame);
    let example = button("插入範例", "quiet");
    example.set_halign(Align::Start);
    style.append(&example);
    let example_buffer = buffer.clone();
    example.connect_clicked(move |_| {
        example_buffer.insert_at_cursor(".hud { background-color: rgba(12, 17, 25, 0.85); }\n.hud .metric-value { color: #f1f5fa; }\n.hud .chart { color: #62dda6; }\n");
    });

    let sources = page(
        "顯示與資料來源",
        "設定何時顯示面板，以及要讀取的遊戲與統計來源。",
    );
    let enabled = gtk::Switch::new();
    enabled.set_active(config.overlay);
    enabled.set_valign(Align::Center);
    enabled.update_property(&[gtk::accessible::Property::Label("啟用面板")]);
    let master = GtkBox::new(Orientation::Horizontal, 10);
    master.add_css_class("master");
    let master_title = label("啟用遊戲內面板", "field-title");
    master_title.set_hexpand(true);
    master.append(&master_title);
    master.append(&enabled);
    layout.append(&master);
    add_page(&stack, &layout, "layout", "配置");
    add_page(&stack, &style, "style", "樣式");
    let auto = check("僅在目標遊戲運行時顯示", config.auto_show);
    let hide = check("滑鼠移入時隱藏並允許點擊穿透", config.hover_hide);
    let behavior = GtkBox::new(Orientation::Vertical, 10);
    behavior.add_css_class("settings-group");
    for control in [&auto, &hide] {
        behavior.append(control);
    }
    sources.append(&behavior);
    sources.append(&label("資料來源", "group-title"));
    let target = entry(&config.target);
    let timing = entry(&config.timing_path);
    let log_limit = number(
        config.timing_log_limit_mb as i32,
        0.,
        crate::config::LOG_LIMIT_MAX.into(),
    );
    log_limit.set_increments(10., 100.);
    log_limit.set_tooltip_text(Some(LOG_LIMIT_HELP));
    let gnumon = entry(&config.gnumon);
    let detect = check("自動偵測遊戲", config.auto_detect);
    target.set_sensitive(!config.auto_detect);
    let target_entry = target.clone();
    detect.connect_toggled(move |detect| target_entry.set_sensitive(!detect.is_active()));
    sources.append(&detect);
    field(&sources, "遊戲執行檔", &target);
    field(&sources, "NGX 影格日誌", &timing);
    field(&sources, "日誌上限 (MB)", &log_limit);
    let limit_note = label(LOG_LIMIT_HELP, "muted");
    limit_note.set_wrap(true);
    sources.append(&limit_note);
    field(&sources, "GNUMON CLI", &gnumon);
    let note = label(
        "FPS 依序顯示原生與輸出幀率。沒有 GNUMON 資料時，輸出幀率由 NGX 日誌估算。",
        "muted",
    );
    note.set_wrap(true);
    sources.append(&note);
    sources.append(&label("GPU", "group-title"));
    let gpu = gpu_picker(&config.gpu);
    field(&sources, "監控 GPU", &gpu.drop);
    let gpu_note = label(
        "「自動」會挑選主要 GPU。只有更改選擇並按「套用變更」才會寫入此設定。",
        "muted",
    );
    gpu_note.set_wrap(true);
    sources.append(&gpu_note);
    sources.append(&label("遊戲設定檔", "group-title"));
    let profiles = profile_group();
    sources.append(&profiles.group);
    sources.append(&label("錄製", "group-title"));
    let recording = recording_group();
    sources.append(&recording.group);
    sources.append(&label("診斷", "group-title"));
    let (diagnostics, cells) = diagnostics_group();
    sources.append(&diagnostics);
    add_page(&stack, &sources, "sources", "來源");

    let footer = GtkBox::new(Orientation::Horizontal, 10);
    footer.add_css_class("footer");
    let status = label(
        &error.unwrap_or_else(|| overlay.as_ref().err().copied().unwrap_or("").to_string()),
        "muted",
    );
    status.set_ellipsize(gtk::pango::EllipsizeMode::End);
    status.set_hexpand(true);
    footer.append(&status);
    let save = button("套用變更", "primary");
    let reload_tiles = button("重新載入指標", "quiet");
    reload_tiles.set_tooltip_text(Some("捨棄未儲存的指標變更，其他編輯會保留"));
    reload_tiles.set_visible(false);
    footer.append(&reload_tiles);
    footer.append(&preview);
    footer.append(&save);
    let quit = button("結束 Vitals Monitor", "quiet");
    sidebar.append(&quit);
    root.append(&footer);

    let keep_running = Rc::new(std::cell::Cell::new(config.overlay && overlay.is_ok()));
    let can_hide = Rc::clone(&keep_running);
    let close_app = app.downgrade();
    window.connect_close_request(move |window| {
        if can_hide.get() {
            window.set_visible(false);
            glib::Propagation::Stop
        } else {
            if let Some(app) = close_app.upgrade() {
                app.quit();
            }
            glib::Propagation::Proceed
        }
    });
    let app_weak = app.downgrade();
    quit.connect_clicked(move |_| {
        if let Some(app) = app_weak.upgrade() {
            app.quit();
        }
    });

    // What the widgets were last loaded or saved from. A draft is compared against it, so only
    // settings this window's user actually edited are saved; the rest (including the blacklist,
    // which this window has no controls for) are never rewritten from a stale copy.
    let shown = Rc::new(RefCell::new(config.clone()));
    let read_draft = Rc::new({
        let shown = Rc::clone(&shown);
        let tiles = Rc::clone(&tiles);
        move || Config {
            tiles: tiles.borrow().clone(),
            columns: columns.value_as_int() as u32,
            width: width.value_as_int(),
            x: x.value_as_int(),
            y: y.value_as_int(),
            corner: corner.selected().min(3),
            hover_hide: hide.is_active(),
            overlay: enabled.is_active(),
            auto_show: auto.is_active(),
            auto_detect: detect.is_active(),
            css: buffer
                .text(&buffer.start_iter(), &buffer.end_iter(), true)
                .to_string(),
            target: target.text().trim().to_string(),
            timing_path: timing.text().trim().to_string(),
            timing_log_limit_mb: log_limit.value_as_int().max(0) as u32,
            gnumon: gnumon.text().trim().to_string(),
            gpu: gpu
                .selected_id()
                .unwrap_or_else(|| shown.borrow().gpu.clone()),
            ..shown.borrow().clone()
        }
    });
    let applied = Rc::new(RefCell::new(config));
    let applied_for_profiles = Rc::clone(&applied);
    let preview_on = Rc::new(std::cell::Cell::new(false));
    let style = Rc::new(move |provider: CssProvider| {
        if let Some(old) = active_css.borrow_mut().replace(provider.clone()) {
            gtk::style_context_remove_provider_for_display(&display, &old);
        }
        gtk::style_context_add_provider_for_display(&display, &provider, 800);
    });
    if let Ok(hud) = &overlay {
        let hud = Rc::clone(hud);
        let state = Rc::clone(&applied);
        let showing = Rc::clone(&preview_on);
        let read_draft = Rc::clone(&read_draft);
        let preview_style = Rc::clone(&style);
        let status = status.clone();
        let shown = Rc::clone(&shown);
        preview.connect_clicked(move |button| {
            let enabled = !showing.get();
            let config = if enabled {
                // The draft's edits laid over the file as it is now.
                let patch = shown.borrow().changes(&read_draft());
                match Config::preview(&patch) {
                    Ok(config) => config,
                    Err(error) => {
                        status.set_text(&format!("無法預覽：{error}"));
                        return;
                    }
                }
            } else {
                on_disk(&state)
            };
            match stylesheet(&config.css) {
                Ok(provider) => preview_style(provider),
                Err(error) if enabled => {
                    status.set_text(&format!("CSS 語法有誤：{error}"));
                    return;
                }
                Err(_) => preview_style(stylesheet("").expect("empty CSS")),
            }
            Overlay::set_preview(&hud, enabled, config);
            showing.set(enabled);
            button.set_label(if enabled {
                "關閉預覽"
            } else {
                "預覽面板"
            });
            status.set_text(if enabled {
                "目前顯示未儲存的預覽"
            } else {
                ""
            });
        });
        let hud = Rc::clone(overlay.as_ref().expect("overlay available"));
        let state = Rc::clone(&applied);
        let showing = Rc::clone(&preview_on);
        let style = Rc::clone(&style);
        let preview = preview.clone();
        window.connect_hide(move |_| {
            if showing.replace(false) {
                let config = on_disk(&state);
                if let Ok(provider) = stylesheet(&config.css) {
                    style(provider);
                }
                Overlay::set_preview(&hud, false, config);
                preview.set_label("預覽面板");
            }
        });
    }

    {
        let shown = Rc::clone(&shown);
        let tiles = Rc::clone(&tiles);
        let list = list.clone();
        let expanded = Rc::clone(&expanded);
        let status = status.clone();
        reload_tiles.connect_clicked(move |button| match Config::load() {
            Ok(config) => {
                shown.borrow_mut().tiles.clone_from(&config.tiles);
                tiles.borrow_mut().clone_from(&config.tiles);
                tile_list(&list, &tiles, &expanded);
                status.set_text("已重新載入指標");
                status.set_tooltip_text(None);
                button.set_visible(false);
            }
            Err(error) => {
                status.set_text(&format!("無法重新載入指標：{error}"));
                status.set_tooltip_text(Some(&error.to_string()));
            }
        });
    }

    save.connect_clicked(move |_| {
        let mut draft = read_draft();
        if draft.target.is_empty() {
            status.set_text("請輸入遊戲執行檔名稱。");
            return;
        }
        let patch = shown.borrow().changes(&draft);
        // The draft stays in the window whatever happens below; only a successful save moves on.
        if patch.contains_key("css")
            && let Err(error) = stylesheet(&draft.css)
        {
            status.set_text(&format!("CSS 語法有誤：{error}"));
            status.set_tooltip_text(Some(&error));
            return;
        }
        let next = match Config::update(&patch) {
            Ok(saved) => saved,
            Err(error) => {
                reload_tiles.set_visible(patch.contains_key("tiles"));
                status.set_text(&format!("無法儲存設定：{error}"));
                status.set_tooltip_text(Some(&error.to_string()));
                return;
            }
        };
        reload_tiles.set_visible(false);
        // Reconcile independent tile edits from other windows on a successful save. The
        // next drag or toggle must start from the merged layout the user now sees.
        if draft.tiles != next.tiles {
            draft.tiles.clone_from(&next.tiles);
            tiles.borrow_mut().clone_from(&next.tiles);
            tile_list(&list, &tiles, &expanded);
        }
        *shown.borrow_mut() = draft;
        // What the HUD shows is what is on disk, which may include another editor's changes.
        style(stylesheet(&next.css).unwrap_or_else(|_| stylesheet("").expect("empty CSS")));
        if let Ok(hud) = &overlay {
            Overlay::set_preview(hud, false, next.clone());
        }
        keep_running.set(next.overlay && overlay.is_ok());
        *applied.borrow_mut() = next;
        preview_on.set(false);
        preview.set_label("預覽面板");
        let summary = if keep_running.get() {
            "已套用"
        } else {
            "已儲存 · 面板未啟用"
        };
        status.set_text(if let Err(error) = &overlay {
            error
        } else {
            summary
        });
        status.set_tooltip_text(None);
    });
    connect_profiles(&profiles, &applied_for_profiles);
    let update_recording = connect_recording(&recording, &overlay_for_recording);
    watch_diagnostics(
        &window,
        &stack,
        cells,
        overlay_for_diagnostics,
        update_recording,
    );
    window.present();
}

/// The settings now on disk. A preview ends by restoring them, not the copy from when the window
/// opened, which another editor may have replaced since.
fn on_disk(fallback: &Rc<RefCell<Config>>) -> Config {
    let config = Config::load().unwrap_or_else(|_| fallback.borrow().clone());
    *fallback.borrow_mut() = config.clone();
    config
}

/// The diagnostics lines. The backend decides how many rows there are (profile and recording
/// rows were added), so cells are created as rows arrive and surplus ones are blanked.
struct Diagnostics {
    group: GtkBox,
    cells: RefCell<Vec<(Label, Label)>>,
}

type DiagnosticRows = Rc<Diagnostics>;

fn diagnostics_group() -> (GtkBox, DiagnosticRows) {
    let group = GtkBox::new(Orientation::Vertical, 8);
    group.add_css_class("settings-group");
    let rows = Rc::new(Diagnostics {
        group: group.clone(),
        cells: RefCell::new(Vec::new()),
    });
    (group, rows)
}

fn diagnostic_cell(group: &GtkBox) -> (Label, Label) {
    let row = GtkBox::new(Orientation::Horizontal, 12);
    let name = label("", "diag-label");
    name.set_valign(Align::Start);
    let text = label("", "muted");
    text.set_wrap(true);
    text.set_hexpand(true);
    text.set_selectable(true);
    row.append(&name);
    row.append(&text);
    group.append(&row);
    (name, text)
}

fn render_diagnostics(diagnostics: &DiagnosticRows, rows: &[Row]) {
    let mut cells = diagnostics.cells.borrow_mut();
    while cells.len() < rows.len() {
        cells.push(diagnostic_cell(&diagnostics.group));
    }
    for (i, (name, text)) in cells.iter().enumerate() {
        let row = rows.get(i);
        let (label, body) = row.map_or(("", ""), |r| (r.label, r.text.as_str()));
        if name.text() != label {
            name.set_text(label);
        }
        if text.text() != body {
            text.set_text(body);
        }
        for (class, level) in [("diag-ok", Level::Ok), ("diag-warn", Level::Warn)] {
            if row.is_some_and(|r| r.level == level) {
                text.add_css_class(class);
            } else {
                text.remove_css_class(class);
            }
        }
    }
}

/// Refreshes the diagnostics once a second, and only while they can be seen: this window is
/// showing and the sources page is the one in front. Otherwise no timer exists.
fn watch_diagnostics(
    window: &ApplicationWindow,
    stack: &gtk::Stack,
    cells: DiagnosticRows,
    overlay: Result<Rc<RefCell<Overlay>>, &'static str>,
    recording: Rc<dyn Fn()>,
) {
    let timer = Rc::new(RefCell::new(None::<glib::SourceId>));
    let refresh = Rc::new(move || {
        let rows = match &overlay {
            Ok(hud) => hud.borrow().status().rows(),
            Err(reason) => vec![Row {
                label: "狀態",
                text: format!("面板無法使用，無法診斷：{reason}"),
                level: Level::Warn,
            }],
        };
        render_diagnostics(&cells, &rows);
        recording();
    });
    let sync = {
        let (window, stack) = (window.downgrade(), stack.downgrade());
        Rc::new(move || {
            let visible = window.upgrade().zip(stack.upgrade()).is_some_and(|(w, s)| {
                w.is_visible() && s.visible_child_name().is_some_and(|n| n == "sources")
            });
            let mut timer = timer.borrow_mut();
            match (visible, timer.is_some()) {
                (true, false) => {
                    refresh();
                    let refresh = Rc::clone(&refresh);
                    *timer = Some(glib::timeout_add_local(Duration::from_secs(1), move || {
                        refresh();
                        glib::ControlFlow::Continue
                    }));
                }
                (false, true) => {
                    if let Some(id) = timer.take() {
                        id.remove();
                    }
                }
                _ => (),
            }
        })
    };
    let on_page = Rc::clone(&sync);
    stack.connect_visible_child_name_notify(move |_| on_page());
    let on_window = Rc::clone(&sync);
    window.connect_visible_notify(move |_| on_window());
    // `present` maps the window after this returns.
    glib::idle_add_local_once(move || sync());
}

fn warn(text: &Label, on: bool) {
    if on {
        text.add_css_class("diag-warn");
    } else {
        text.remove_css_class("diag-warn");
    }
}

fn message_label() -> Label {
    let text = label("", "muted");
    text.set_wrap(true);
    text.set_selectable(true);
    text
}

// ---- GPU selection -------------------------------------------------------------------------

struct GpuPicker {
    drop: DropDown,
    /// Persisted value per row; the empty string is automatic selection.
    ids: Vec<String>,
}

impl GpuPicker {
    fn selected_id(&self) -> Option<String> {
        self.ids.get(self.drop.selected() as usize).cloned()
    }
}

fn gpu_picker(current: &str) -> GpuPicker {
    let mut ids = vec![String::new()];
    let mut names = vec!["自動".to_string()];
    for choice in gpu_devices() {
        names.push(format!("{} ({})", choice.name, choice.pci));
        ids.push(choice.id);
    }
    // A saved GPU that is not present now stays selectable, so merely opening this window and
    // applying never silently replaces it.
    let selected = match ids.iter().position(|id| id == current) {
        Some(index) => index,
        None => {
            names.push(format!("未偵測到：{current}"));
            ids.push(current.to_string());
            ids.len() - 1
        }
    };
    let strings: Vec<&str> = names.iter().map(String::as_str).collect();
    let drop = DropDown::from_strings(&strings);
    drop.set_selected(selected as u32);
    drop.update_property(&[gtk::accessible::Property::Label("監控 GPU")]);
    GpuPicker { drop, ids }
}

// ---- Game profiles -------------------------------------------------------------------------

#[derive(Clone)]
struct ProfileUi {
    group: GtkBox,
    list: GtkBox,
    name: Entry,
    selector: Entry,
    save: Button,
    message: Label,
}

fn profile_group() -> ProfileUi {
    let group = GtkBox::new(Orientation::Vertical, 8);
    group.add_css_class("settings-group");
    let list = GtkBox::new(Orientation::Vertical, 4);
    group.append(&list);
    let name = entry("");
    name.set_placeholder_text(Some("設定檔名稱"));
    let selector = entry("");
    selector.set_placeholder_text(Some("steam:1234 或 exe:game.exe"));
    field(&group, "名稱", &name);
    field(&group, "對應遊戲", &selector);
    let save = button("儲存已套用的設定", "quiet");
    save.set_halign(Align::Start);
    group.append(&save);
    let note = label(
        "設定檔會儲存目前「已套用」的面板配置，尚未按「套用變更」的編輯不會包含在內。同名設定檔會被覆寫。",
        "muted",
    );
    note.set_wrap(true);
    group.append(&note);
    let message = message_label();
    group.append(&message);
    ProfileUi {
        group,
        list,
        name,
        selector,
        save,
        message,
    }
}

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
    let bad = || "對應遊戲格式應為 steam:APPID（非零）或 exe:執行檔名稱".to_string();
    match text.trim().split_once(':').ok_or_else(bad)? {
        ("steam", id) => match id.trim().parse::<u32>() {
            Ok(id) if id != 0 => Ok((id, String::new())),
            _ => Err(bad()),
        },
        ("exe", exe) if !exe.trim().is_empty() => Ok((0, exe.trim().to_string())),
        _ => Err(bad()),
    }
}

fn refresh_profiles(ui: &ProfileUi) {
    while let Some(child) = ui.list.first_child() {
        ui.list.remove(&child);
    }
    let store = match ProfileStore::open_default() {
        Ok(store) => store,
        Err(error) => {
            ui.message.set_text(&format!("無法讀取設定檔：{error}"));
            warn(&ui.message, true);
            return;
        }
    };
    let profiles = store.list();
    if profiles.is_empty() {
        ui.list.append(&label("尚無設定檔。", "muted"));
    }
    for profile in profiles {
        let row = GtkBox::new(Orientation::Horizontal, 8);
        let words = GtkBox::new(Orientation::Vertical, 2);
        words.set_hexpand(true);
        words.append(&label(&profile.name, "tile-name"));
        words.append(&label(
            &selector_text(profile.steam_app_id, &profile.executable),
            "tile-description",
        ));
        row.append(&words);
        let edit = button("覆寫", "quiet");
        edit.set_tooltip_text(Some("把名稱與對應遊戲填入下方欄位，再按儲存即可覆寫"));
        let remove = button("移除", "quiet");
        for widget in [&edit, &remove] {
            widget.set_valign(Align::Center);
            row.append(widget);
        }
        let (name, selector) = (ui.name.clone(), ui.selector.clone());
        let (id, exe, title) = (
            profile.steam_app_id,
            profile.executable.clone(),
            profile.name.clone(),
        );
        edit.connect_clicked(move |_| {
            name.set_text(&title);
            selector.set_text(&if id != 0 {
                format!("steam:{id}")
            } else {
                format!("exe:{exe}")
            });
        });
        let owner = ui;
        let ui = ui.clone();
        let title = profile.name;
        remove.connect_clicked(move |_| {
            let result = ProfileStore::open_default()
                .and_then(|store| store.remove(&title))
                .map(|removed| {
                    if removed {
                        format!("已移除設定檔「{title}」")
                    } else {
                        format!("找不到設定檔「{title}」")
                    }
                });
            match result {
                Ok(text) => {
                    ui.message.set_text(&text);
                    warn(&ui.message, false);
                }
                Err(error) => {
                    ui.message.set_text(&format!("無法移除設定檔：{error}"));
                    warn(&ui.message, true);
                }
            }
            refresh_profiles(&ui);
        });
        owner.list.append(&row);
    }
}

fn connect_profiles(ui: &ProfileUi, applied: &Rc<RefCell<Config>>) {
    refresh_profiles(ui);
    let ui_ref = ui.clone();
    let applied = Rc::clone(applied);
    ui.save.connect_clicked(move |_| {
        let ui = &ui_ref;
        let name = ui.name.text().trim().to_string();
        let result = if name.is_empty() {
            Err("請輸入設定檔名稱。".to_string())
        } else {
            parse_selector(&ui.selector.text()).and_then(|(id, exe)| {
                let store = ProfileStore::open_default().map_err(|e| e.to_string())?;
                let config = on_disk(&applied);
                store
                    .upsert_from_config(&name, id, &exe, &config)
                    .map_err(|e| e.to_string())
            })
        };
        match result {
            Ok(outcome) => {
                let verb = match outcome {
                    UpsertOutcome::Created => "已建立",
                    UpsertOutcome::Updated => "已更新",
                    UpsertOutcome::Unchanged => "沒有變更",
                };
                ui.message.set_text(&format!("{verb}設定檔「{name}」"));
                warn(&ui.message, false);
            }
            Err(error) => {
                ui.message.set_text(&format!("無法儲存設定檔：{error}"));
                warn(&ui.message, true);
            }
        }
        refresh_profiles(ui);
    });
}

// ---- Recording -----------------------------------------------------------------------------

#[derive(Clone)]
struct RecordUi {
    group: GtkBox,
    start: Button,
    stop: Button,
    status: Label,
    summary: Label,
    /// The outcome of the last button press. Polling never writes here, so an error stays until
    /// the next action.
    notice: Label,
}

fn recording_group() -> RecordUi {
    let group = GtkBox::new(Orientation::Vertical, 8);
    group.add_css_class("settings-group");
    let controls = GtkBox::new(Orientation::Horizontal, 8);
    let start = button("開始錄製", "quiet");
    let stop = button("停止並產生摘要", "quiet");
    stop.set_sensitive(false);
    controls.append(&start);
    controls.append(&stop);
    group.append(&controls);
    let (status, summary, notice) = (message_label(), message_label(), message_label());
    group.append(&notice);
    group.append(&status);
    group.append(&summary);
    RecordUi {
        group,
        start,
        stop,
        status,
        summary,
        notice,
    }
}

fn clock(ms: u64) -> String {
    let secs = ms / 1000;
    format!("{:02}:{:02}", secs / 60, secs % 60)
}

fn describe_status(now: &RecordingStatus) -> String {
    let mut out = format!("錄製中 · {} · {} 筆", clock(now.elapsed_ms), now.samples);
    if let Some(game) = &now.game {
        out.push_str(&format!(" · {game}"));
    }
    if now.truncated {
        out.push_str(" · 已達筆數上限");
    }
    out.push_str(&format!("\n{}", now.csv_path));
    if let Some(error) = &now.error {
        out.push_str(&format!("\n錯誤：{error}"));
    }
    out
}

fn describe_summary(summary: &RecordingSummary) -> String {
    let number = |value: Option<f64>| value.map_or_else(|| "--".to_string(), |v| format!("{v:.1}"));
    let mut out = format!(
        "{} · {} · {} 筆",
        if summary.status == "completed" {
            "上次錄製完成"
        } else {
            "上次錄製結束（發生錯誤，已保留部分資料）"
        },
        clock(summary.duration_ms),
        summary.samples
    );
    if summary.truncated {
        out.push_str(" · 已達筆數上限");
    }
    out.push_str(&format!(
        "\n平均原生 {} FPS · 平均輸出 {} FPS · 影格時間 P95 {} ms",
        number(summary.native_fps.mean_of_samples),
        number(summary.output_fps.mean_of_samples),
        number(summary.frame_time.p95_ms_approx),
    ));
    out.push_str(&format!("\nCSV：{}", summary.csv_path));
    match (&summary.summary_path, &summary.summary_error) {
        (Some(path), _) => out.push_str(&format!("\n摘要：{path}")),
        (None, Some(error)) => out.push_str(&format!("\n無法寫入摘要：{error}")),
        _ => (),
    }
    if let Some(error) = &summary.error {
        out.push_str(&format!("\n錯誤：{error}"));
    }
    out
}

fn set_text(text: &Label, value: &str) {
    if text.text() != value {
        text.set_text(value);
    }
}

/// Shows what the overlay reports now: the live recording, or, when idle, the last finished one
/// (including a recording that ended by itself). An idle report clears the live line but leaves
/// the notice alone, so an error from a button press is never wiped by polling.
fn render_recording(ui: &RecordUi, report: &RecordingReport) {
    ui.start.set_sensitive(!report.active && !report.saving);
    ui.stop.set_sensitive(report.active);
    match (&report.current, report.active) {
        (Some(now), true) => {
            set_text(&ui.status, &describe_status(now));
            warn(&ui.status, now.error.is_some() || now.truncated);
        }
        _ if report.saving => {
            set_text(&ui.status, "已停止錄製，正在儲存摘要…");
            warn(&ui.status, false);
        }
        _ => {
            set_text(&ui.status, "");
            warn(&ui.status, false);
        }
    }
    match (&report.last, report.active) {
        (Some(last), false) => {
            set_text(&ui.summary, &describe_summary(last));
            warn(&ui.summary, last.status != "completed");
        }
        _ => {
            set_text(&ui.summary, "");
            warn(&ui.summary, false);
        }
    }
}

/// Wires the buttons and returns the refresh the diagnostics timer calls.
fn connect_recording(
    ui: &RecordUi,
    overlay: &Result<Rc<RefCell<Overlay>>, &'static str>,
) -> Rc<dyn Fn()> {
    let Ok(hud) = overlay else {
        ui.start.set_sensitive(false);
        ui.notice.set_text("面板無法使用，無法錄製。");
        warn(&ui.notice, true);
        return Rc::new(|| ());
    };
    let update: Rc<dyn Fn()> = {
        let (hud, ui) = (Rc::clone(hud), ui.clone());
        Rc::new(move || {
            let report = hud.borrow().record_status();
            render_recording(&ui, &report);
        })
    };
    {
        let (hud, button_ui, update) = (Rc::clone(hud), ui.clone(), Rc::clone(&update));
        ui.start.connect_clicked(move |_| {
            match Overlay::record_start(&hud) {
                Ok(_) => {
                    button_ui.notice.set_text("");
                    warn(&button_ui.notice, false);
                }
                Err(error) => {
                    button_ui.notice.set_text(&format!("無法開始錄製：{error}"));
                    warn(&button_ui.notice, true);
                }
            }
            update();
        });
    }
    {
        let (hud, button_ui, update) = (Rc::clone(hud), ui.clone(), Rc::clone(&update));
        ui.stop.connect_clicked(move |_| {
            Overlay::record_stop(&hud);
            button_ui.notice.set_text("");
            warn(&button_ui.notice, false);
            update();
        });
    }
    update();
    update
}

fn add_page(stack: &gtk::Stack, page: &GtkBox, name: &str, title: &str) {
    let scroll = ScrolledWindow::new();
    scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
    scroll.set_child(Some(page));
    stack.add_titled(&scroll, Some(name), title);
}

#[cfg(test)]
mod tests {
    use super::drop_index;

    #[test]
    fn inserts_on_the_selected_side_of_a_row() {
        assert_eq!(drop_index(0, 4, false, 6), Some(3));
        assert_eq!(drop_index(0, 5, true, 6), Some(5));
        assert_eq!(drop_index(5, 0, false, 6), Some(0));
        assert_eq!(drop_index(5, 0, true, 6), Some(1));
        assert_eq!(drop_index(1, 1, true, 6), Some(1));
        assert_eq!(drop_index(6, 0, false, 6), None);
    }
}
