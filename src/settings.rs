use crate::{
    config::{Config, Metric, Tile},
    dms::stylesheet,
    overlay::Overlay,
    status::{Level, Row},
    system::gpu_devices,
};
use gtk::{
    Align, Application, ApplicationWindow, Box as GtkBox, Button, CheckButton, CssProvider,
    DropDown, Entry, FlowBox, Frame, Label, ListBox, ListBoxRow, Orientation, ScrolledWindow,
    SpinButton, TextView, gdk, glib, prelude::*,
};
use std::{cell::RefCell, collections::HashSet, rc::Rc, time::Duration};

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
    let gnumon = entry(&config.gnumon);
    field(&sources, "遊戲執行檔", &target);
    field(&sources, "NGX 影格日誌", &timing);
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
    // settings this window's user actually edited are saved; the rest (including the blacklist and
    // auto-detect, which this window has no controls for) are never rewritten from a stale copy.
    let shown = Rc::new(RefCell::new(config.clone()));
    let read_draft = Rc::new({
        let shown = Rc::clone(&shown);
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
            css: buffer
                .text(&buffer.start_iter(), &buffer.end_iter(), true)
                .to_string(),
            target: target.text().trim().to_string(),
            timing_path: timing.text().trim().to_string(),
            gnumon: gnumon.text().trim().to_string(),
            gpu: gpu
                .selected_id()
                .unwrap_or_else(|| shown.borrow().gpu.clone()),
            ..shown.borrow().clone()
        }
    });
    let applied = Rc::new(RefCell::new(config));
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

    save.connect_clicked(move |_| {
        let draft = read_draft();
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
                status.set_text(&format!("無法儲存設定：{error}"));
                status.set_tooltip_text(Some(&error.to_string()));
                return;
            }
        };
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
    watch_diagnostics(&window, &stack, cells, overlay_for_diagnostics);
    window.present();
}

/// The settings now on disk. A preview ends by restoring them, not the copy from when the window
/// opened, which another editor may have replaced since.
fn on_disk(fallback: &Rc<RefCell<Config>>) -> Config {
    let config = Config::load().unwrap_or_else(|_| fallback.borrow().clone());
    *fallback.borrow_mut() = config.clone();
    config
}

type DiagnosticRows = Vec<(Label, Label)>;

fn diagnostics_group() -> (GtkBox, DiagnosticRows) {
    let group = GtkBox::new(Orientation::Vertical, 8);
    group.add_css_class("settings-group");
    let cells = (0..4)
        .map(|_| {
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
        })
        .collect();
    (group, cells)
}

fn render_diagnostics(cells: &DiagnosticRows, rows: &[Row]) {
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
) {
    let timer = Rc::new(RefCell::new(None::<glib::SourceId>));
    let refresh = Rc::new(move || {
        let rows = match &overlay {
            Ok(hud) => hud.borrow_mut().status().rows(),
            Err(reason) => vec![Row {
                label: "狀態",
                text: format!("面板無法使用，無法診斷：{reason}"),
                level: Level::Warn,
            }],
        };
        render_diagnostics(&cells, &rows);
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
