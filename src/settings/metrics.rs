//! Which metrics the HUD shows, and in what order.

use super::{
    session::Session,
    widgets::{self, label},
};
use crate::config::Metric;
use crate::i18n::{tr, trf};
use gtk::{
    Align, Box as GtkBox, Button, CheckButton, FlowBox, Image, ListBox, ListBoxRow, Orientation,
    Revealer, accessible::Property, gdk, glib, prelude::*,
};
use std::{
    cell::Cell,
    rc::{Rc, Weak},
};

fn name(metric: Metric) -> &'static str {
    match metric {
        Metric::Gpu => "GPU",
        Metric::Vram => "VRAM",
        Metric::Cpu => "CPU",
        Metric::Ram => "RAM",
        Metric::GameProc => tr("遊戲程序"),
        Metric::Disk => tr("磁碟 / NVMe"),
        Metric::Network => tr("網路流量"),
        Metric::Fps => "FPS",
        Metric::FrameStats => tr("影格穩定度"),
        Metric::Dlss => tr("DLSS / 插幀"),
        Metric::FrameTime => tr("影格時間"),
    }
}

fn field_name(metric: Metric, id: &str) -> &str {
    metric
        .field_defs()
        .iter()
        .find(|&&(key, _)| key == id)
        .map_or(id, |&(_, name)| crate::i18n::tr(name))
}

pub fn build(session: &Rc<Session>) -> GtkBox {
    let page = widgets::page();
    let list = ListBox::new();
    list.set_selection_mode(gtk::SelectionMode::None);
    list.add_css_class("card");
    fill(&list, session);
    page.append(&list);
    page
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

fn move_tile(list: &ListBox, session: &Rc<Session>, from: usize, to: usize) {
    if from != to {
        session.edit(|config| {
            let tile = config.tiles.remove(from);
            config.tiles.insert(to, tile);
        });
        fill(list, session);
    }
    // The rows were just rebuilt; focus the moved tile's grip once GTK has settled them, so
    // repeated arrow presses keep working.
    let list = list.downgrade();
    glib::idle_add_local_once(move || {
        // row > wrapper > content > grip
        if let Some(grip) = list
            .upgrade()
            .and_then(|list| list.row_at_index(to as i32))
            .and_then(|row| row.child())
            .and_then(|wrapper| wrapper.first_child())
            .and_then(|content| content.first_child())
        {
            grip.grab_focus();
        }
    });
}

fn fill(list: &ListBox, session: &Rc<Session>) {
    while let Some(child) = list.first_child() {
        list.remove(&child);
    }
    for index in 0..session.draft().tiles.len() {
        list.append(&tile_row(list, session, index));
    }
}

fn tile_row(list: &ListBox, session: &Rc<Session>, index: usize) -> ListBoxRow {
    let tile = session.draft().tiles.swap_remove(index);
    let metric = tile.metric;
    let row = ListBoxRow::new();
    row.set_activatable(false);
    row.set_selectable(false);
    // The controls inside take the focus; the row itself has nothing to activate.
    row.set_focusable(false);
    row.add_css_class("tile");
    let wrapper = GtkBox::new(Orientation::Vertical, 0);
    row.set_child(Some(&wrapper));
    let content = GtkBox::new(Orientation::Horizontal, 8);
    content.add_css_class("line");
    wrapper.append(&content);

    let grip = grip(metric);
    content.append(&grip);

    let title = label(name(metric), "title");
    title.set_hexpand(true);
    let count = label("", "muted");
    let chevron = Image::from_icon_name("pan-end-symbolic");
    let heading = GtkBox::new(Orientation::Horizontal, 8);
    heading.append(&title);
    heading.append(&count);
    heading.append(&chevron);
    let details = Button::new();
    details.set_child(Some(&heading));
    details.set_hexpand(true);
    details.set_valign(Align::Center);
    details.add_css_class("details");
    details.update_property(&[Property::Label(&trf("{0}細項", &[&name(metric)]))]);
    content.append(&details);

    let fields = FlowBox::new();
    fields.set_selection_mode(gtk::SelectionMode::None);
    fields.set_homogeneous(true);
    fields.set_min_children_per_line(2);
    fields.set_max_children_per_line(3);
    fields.add_css_class("fields");
    let refresh: Rc<dyn Fn(&Session)> = {
        let (title, count, fields) = (title.clone(), count.clone(), fields.downgrade());
        Rc::new(move |session| {
            let tile = &session.draft().tiles[index];
            let shown = tile.fields.iter().filter(|f| f.enabled).count();
            count.set_text(&format!("{shown}/{}", tile.fields.len()));
            widgets::set_class(&title, "muted", !tile.enabled);
            if let Some(fields) = fields.upgrade() {
                fields.set_sensitive(tile.enabled);
            }
        })
    };
    refresh(session);
    for (position, field) in tile.fields.iter().enumerate() {
        let check = CheckButton::with_label(field_name(metric, &field.id));
        check.set_active(field.enabled);
        let (session, refresh) = (Rc::clone(session), Rc::clone(&refresh));
        check.connect_toggled(move |check| {
            session.edit(|config| {
                config.tiles[index].fields[position].enabled = check.is_active();
            });
            refresh(&session);
        });
        fields.insert(&check, -1);
    }
    // The checkbox is the thing to focus, not the cell around it.
    let mut cell = fields.first_child();
    while let Some(child) = cell {
        child.set_focusable(false);
        cell = child.next_sibling();
    }
    let reveal = Revealer::new();
    reveal.set_transition_type(gtk::RevealerTransitionType::SlideDown);
    reveal.set_transition_duration(180);
    reveal.set_child(Some(&fields));
    wrapper.append(&reveal);

    let show = move |details: &Button, open: bool| {
        chevron.set_icon_name(Some(if open {
            "pan-down-symbolic"
        } else {
            "pan-end-symbolic"
        }));
        details.update_state(&[gtk::accessible::State::Expanded(Some(open))]);
        reveal.set_reveal_child(open);
    };
    show(&details, session.expanded.borrow().contains(&metric));
    let owner = Rc::clone(session);
    details.connect_clicked(move |details| {
        let mut expanded = owner.expanded.borrow_mut();
        let open = expanded.insert(metric);
        if !open {
            expanded.remove(&metric);
        }
        show(details, open);
    });

    let owner = Rc::clone(session);
    let toggle = widgets::switch(
        &trf("顯示{0}", &[&name(metric)]),
        tile.enabled,
        move |active| {
            owner.edit(|config| config.tiles[index].enabled = active);
            refresh(&owner);
        },
    );
    content.append(&toggle);

    let (weak_list, weak_session) = (list.downgrade(), Rc::downgrade(session));
    let keys = gtk::EventControllerKey::new();
    keys.connect_key_pressed(move |_, key, _, _| {
        let (Some(list), Some(session)) = (weak_list.upgrade(), weak_session.upgrade()) else {
            return glib::Propagation::Proceed;
        };
        let to = match key {
            gdk::Key::Up => index.checked_sub(1),
            gdk::Key::Down => Some(index + 1).filter(|to| *to < session.draft().tiles.len()),
            _ => return glib::Propagation::Proceed,
        };
        if let Some(to) = to {
            move_tile(&list, &session, index, to);
        }
        glib::Propagation::Stop
    });
    grip.add_controller(keys);
    attach_drag(&grip, list, &Rc::downgrade(session), index);
    row
}

fn grip(metric: Metric) -> GtkBox {
    let grip = GtkBox::new(Orientation::Horizontal, 0);
    grip.set_focusable(true);
    grip.set_valign(Align::Center);
    grip.add_css_class("grip");
    grip.set_tooltip_text(Some(tr("拖曳重新排序，或聚焦後按上、下鍵")));
    grip.set_cursor_from_name(Some("grab"));
    grip.update_property(&[Property::Label(&trf("排序：{0}", &[&name(metric)]))]);
    // Drawn, because not every icon theme has a drag handle.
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
    grip
}

fn attach_drag(grip: &GtkBox, list: &ListBox, session: &Weak<Session>, index: usize) {
    let gesture = gtk::GestureDrag::new();
    gesture.set_button(1);
    gesture.set_propagation_phase(gtk::PropagationPhase::Capture);
    let origin = Rc::new(Cell::new(None));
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
    let session = Weak::clone(session);
    gesture.connect_drag_end(move |_, _, dy| {
        let (Some(list), Some(session)) = (weak_list.upgrade(), session.upgrade()) else {
            return;
        };
        clear_drop(&list);
        let count = rows(&list).len();
        if let Some((target, after)) = origin
            .take()
            .filter(|_| dy.abs() >= 4.)
            .and_then(|y| insertion_at(&list, y + dy.round() as i32))
            && let Some(to) = drop_index(index, target, after, count)
        {
            // Not from inside the gesture, which belongs to a row this replaces.
            glib::idle_add_local_once(move || move_tile(&list, &session, index, to));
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
