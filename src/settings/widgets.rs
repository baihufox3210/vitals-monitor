//! Building blocks shared by the settings pages.

use crate::i18n::tr;
use gtk::{
    Box as GtkBox, Button, Entry, Label, Orientation, SpinButton, Switch, accessible::Property,
    glib, prelude::*,
};
use std::{cell::Cell, rc::Rc, time::Duration};

/// Pages stop growing here, so rows stay readable in a maximised or tiled window.
const MAX_WIDTH: i32 = 720;

mod imp {
    use super::MAX_WIDTH;
    use gtk::{Orientation, SizeRequestMode, Widget, glib, prelude::*, subclass::prelude::*};

    #[derive(Default)]
    pub struct Clamp;

    #[glib::object_subclass]
    impl ObjectSubclass for Clamp {
        const NAME: &'static str = "VitalsClamp";
        type Type = super::Clamp;
        type ParentType = gtk::LayoutManager;
    }

    impl ObjectImpl for Clamp {}

    impl LayoutManagerImpl for Clamp {
        fn request_mode(&self, _: &Widget) -> SizeRequestMode {
            SizeRequestMode::HeightForWidth
        }

        fn measure(
            &self,
            widget: &Widget,
            orientation: Orientation,
            for_size: i32,
        ) -> (i32, i32, i32, i32) {
            let Some(child) = widget.first_child() else {
                return (0, 0, -1, -1);
            };
            if orientation == Orientation::Horizontal {
                let (min, natural, ..) = child.measure(orientation, -1);
                (min, natural.min(MAX_WIDTH).max(min), -1, -1)
            } else {
                let width = if for_size < 0 {
                    -1
                } else {
                    for_size.min(MAX_WIDTH)
                };
                let (min, natural, ..) = child.measure(orientation, width);
                (min, natural, -1, -1)
            }
        }

        fn allocate(&self, widget: &Widget, width: i32, height: i32, _: i32) {
            if let Some(child) = widget.first_child() {
                let inner = width.min(MAX_WIDTH);
                child.size_allocate(
                    &gtk::Allocation::new((width - inner) / 2, 0, inner, height),
                    -1,
                );
            }
        }
    }
}

glib::wrapper! {
    pub struct Clamp(ObjectSubclass<imp::Clamp>) @extends gtk::LayoutManager;
}

/// Centres `child` and limits its width.
pub fn clamp(child: &impl IsA<gtk::Widget>) -> GtkBox {
    let holder = GtkBox::new(Orientation::Vertical, 0);
    holder.set_layout_manager(Some(glib::Object::new::<Clamp>()));
    holder.append(child);
    holder
}

pub fn label(text: &str, class: &str) -> Label {
    let label = Label::new(Some(text));
    label.set_xalign(0.);
    label.add_css_class(class);
    label
}

/// Text that is as long as its content needs, such as a path or an error.
pub fn message(class: &str) -> Label {
    let text = label("", class);
    text.set_wrap(true);
    text.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    text.set_visible(false);
    text
}

/// Shows `text`, or nothing when it is empty. Unchanged text keeps the user's selection.
pub fn set_message(label: &Label, text: &str, warn: bool) {
    if label.text() != text {
        label.set_text(text);
    }
    label.set_visible(!text.is_empty());
    set_class(label, "warn", warn);
}

pub fn set_class(widget: &impl IsA<gtk::Widget>, class: &str, on: bool) {
    if on {
        widget.add_css_class(class);
    } else {
        widget.remove_css_class(class);
    }
}

pub fn button(text: &str, class: &str) -> Button {
    let button = Button::with_label(text);
    button.add_css_class(class);
    button.set_valign(gtk::Align::Center);
    button
}

/// A button that only acts on a second press, for changes that cannot be undone.
pub fn confirm_button(text: &'static str, action: impl Fn() + 'static) -> Button {
    let button = button(text, "quiet");
    let armed = Rc::new(Cell::new(0u32));
    button.connect_clicked(move |button| {
        if armed.replace(0) != 0 {
            button.set_label(text);
            button.remove_css_class("armed");
            action();
            return;
        }
        // Names this press, so an older timeout cannot disarm a newer one.
        thread_local!(static PRESSES: Cell<u32> = const { Cell::new(0) });
        let press = PRESSES.get().wrapping_add(1).max(1);
        PRESSES.set(press);
        armed.set(press);
        button.set_label(tr("確定？"));
        button.add_css_class("armed");
        let (weak, armed) = (button.downgrade(), Rc::clone(&armed));
        glib::timeout_add_local_once(Duration::from_secs(3), move || {
            if armed.get() == press {
                armed.set(0);
                if let Some(button) = weak.upgrade() {
                    button.set_label(text);
                    button.remove_css_class("armed");
                }
            }
        });
    });
    button
}

pub fn page() -> GtkBox {
    let page = GtkBox::new(Orientation::Vertical, 20);
    page.add_css_class("page");
    page
}

/// Adds a titled card to `page` and returns the card.
pub fn section(page: &GtkBox, title: &str) -> GtkBox {
    let group = GtkBox::new(Orientation::Vertical, 6);
    group.append(&label(title, "group-title"));
    let card = GtkBox::new(Orientation::Vertical, 0);
    card.add_css_class("card");
    group.append(&card);
    page.append(&group);
    card
}

/// One line of a card: a title, its control, and an optional note below.
#[derive(Clone)]
pub struct Row {
    pub root: GtkBox,
    note: Label,
}

impl Row {
    pub fn note(&self, text: &str, warn: bool) {
        set_message(&self.note, text, warn);
    }

    /// Lets the user copy the note. Not the default, because it also puts the note in the Tab
    /// order.
    pub fn copyable(&self) {
        self.note.set_selectable(true);
    }
}

pub fn row(card: &GtkBox, title: &str, control: &impl IsA<gtk::Widget>) -> Row {
    let root = GtkBox::new(Orientation::Vertical, 0);
    root.add_css_class("row");
    let line = GtkBox::new(Orientation::Horizontal, 12);
    line.add_css_class("line");
    if !title.is_empty() {
        let title = label(title, "title");
        // A field takes the remaining width; any other control sits at the far end.
        title.set_hexpand(!control.hexpands());
        if control.hexpands() {
            title.set_width_chars(13);
        }
        line.append(&title);
        control
            .upcast_ref::<gtk::Widget>()
            .update_property(&[Property::Label(&title.text())]);
    }
    line.append(control);
    root.append(&line);
    let note = message("note");
    root.append(&note);
    card.append(&root);
    Row { root, note }
}

pub fn switch(name: &str, active: bool, changed: impl Fn(bool) + 'static) -> Switch {
    let switch = Switch::new();
    switch.set_valign(gtk::Align::Center);
    switch.set_active(active);
    switch.update_property(&[Property::Label(name)]);
    switch.connect_active_notify(move |switch| changed(switch.is_active()));
    switch
}

pub fn number(
    value: i32,
    (min, max): (i32, i32),
    step: i32,
    changed: impl Fn(i32) + 'static,
) -> SpinButton {
    let spin = SpinButton::with_range(min.into(), max.into(), step.into());
    spin.set_valign(gtk::Align::Center);
    spin.set_width_chars(5);
    spin.set_value(value.into());
    // Scrolling the page must not change whichever number passes under the pointer.
    for controller in spin.observe_controllers().iter::<glib::Object>().flatten() {
        if let Ok(scroll) = controller.downcast::<gtk::EventControllerScroll>() {
            scroll.set_propagation_phase(gtk::PropagationPhase::None);
        }
    }
    // GTK takes a typed number only on Enter or when the focus leaves, which a click on a button
    // that is still disabled does not cause. So report it as it is typed.
    let reported = Cell::new(value);
    let report = Rc::new(move |value: i32| {
        if reported.replace(value) != value {
            changed(value);
        }
    });
    let typed = Rc::clone(&report);
    spin.connect_changed(move |spin| {
        if let Some(value) = typed_number(&spin.text(), (min, max)) {
            typed(value);
        }
    });
    spin.connect_value_changed(move |spin| report(spin.value_as_int()));
    spin
}

/// A number that is complete as it stands; GTK corrects anything else once editing ends.
fn typed_number(text: &str, (min, max): (i32, i32)) -> Option<i32> {
    let value = text.trim().parse().ok()?;
    (min..=max).contains(&value).then_some(value)
}

/// Shows zero as a word, which may also be typed. An empty field means zero too.
pub fn name_zero(spin: &SpinButton, word: &'static str) {
    // Otherwise the field accepts digits only.
    spin.set_numeric(false);
    spin.connect_input(move |spin| {
        let text = spin.text();
        (text.is_empty() || text == word).then_some(Ok(0.))
    });
    spin.connect_output(move |spin| {
        if spin.value_as_int() != 0 {
            return glib::Propagation::Proceed;
        }
        if spin.text() != word {
            spin.set_text(word);
        }
        glib::Propagation::Stop
    });
    spin.update();
}

pub fn entry(value: &str, placeholder: &str, changed: impl Fn(&str) + 'static) -> Entry {
    let entry = Entry::new();
    entry.set_hexpand(true);
    entry.set_valign(gtk::Align::Center);
    entry.set_width_chars(8);
    entry.set_text(value);
    entry.set_placeholder_text(Some(placeholder));
    entry.connect_changed(move |entry| changed(&entry.text()));
    entry
}

#[cfg(test)]
mod tests {
    use super::typed_number;

    #[test]
    fn only_numbers_in_range_count_while_typing() {
        assert_eq!(typed_number("250", (180, 1000)), Some(250));
        for unfinished in ["", "2", "25x", "1001", "不限"] {
            assert_eq!(typed_number(unfinished, (180, 1000)), None, "{unfinished}");
        }
    }
}
