//! The app's stylesheet, in the light or dark colours the desktop asks for.

use crate::dms::stylesheet;
use gtk::{gdk, gio, glib, glib::variant::ToVariant, prelude::*};
use std::cell::RefCell;

const STYLE: &str = include_str!("../settings.css");
const LIGHT: &str = "
@define-color vm_window #f5f6f9;
@define-color vm_card #ffffff;
@define-color vm_tab #ffffff;
@define-color vm_line #e1e4ec;
@define-color vm_text #1b1e28;
@define-color vm_muted #5d6375;
@define-color vm_accent #4753c4;
@define-color vm_on_accent #ffffff;
@define-color vm_warn #a3420b;
";
const DARK: &str = "
@define-color vm_window #151720;
@define-color vm_card #1d202b;
@define-color vm_tab #3a3f52;
@define-color vm_line #2d3140;
@define-color vm_text #eceef5;
@define-color vm_muted #a0a6b8;
@define-color vm_accent #a4afff;
@define-color vm_on_accent #151720;
@define-color vm_warn #ffb07c;
";

const PORTAL: &str = "org.freedesktop.portal.Settings";
const NAMESPACE: &str = "org.freedesktop.appearance";
const KEY: &str = "color-scheme";

thread_local! {
    static CURRENT: RefCell<Option<gtk::CssProvider>> = const { RefCell::new(None) };
}

fn apply(dark: bool) {
    let Some(display) = gdk::Display::default() else {
        return;
    };
    // Popovers and other parts that the stylesheet leaves to GTK follow along. Since 4.20 GTK
    // reads the portal itself and warns about the older property.
    if let Some(settings) = gtk::Settings::default()
        && settings
            .find_property("gtk-interface-color-scheme")
            .is_none()
    {
        settings.set_gtk_application_prefer_dark_theme(dark);
    }
    let colors = if dark { DARK } else { LIGHT };
    let provider = stylesheet(&format!("{colors}{STYLE}")).expect("built-in CSS");
    gtk::style_context_add_provider_for_display(
        &display,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    if let Some(old) = CURRENT.replace(Some(provider)) {
        gtk::style_context_remove_provider_for_display(&display, &old);
    }
}

/// The portal wraps its answer in one or two variants, depending on the method.
fn prefers_dark(mut value: glib::Variant) -> Option<bool> {
    while value.is_type(glib::VariantTy::VARIANT) {
        value = value.as_variant()?;
    }
    match value.get::<u32>()? {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    }
}

/// Follows the desktop's light or dark preference. Without a settings portal, or a preference,
/// GTK's own setting decides.
pub fn install() {
    let fallback = gtk::Settings::default()
        .is_some_and(|settings| settings.is_gtk_application_prefer_dark_theme());
    let portal = gio::DBusProxy::for_bus_sync(
        gio::BusType::Session,
        gio::DBusProxyFlags::DO_NOT_LOAD_PROPERTIES
            | gio::DBusProxyFlags::DO_NOT_AUTO_START_AT_CONSTRUCTION,
        None,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        PORTAL,
        gio::Cancellable::NONE,
    )
    .ok();
    // Before the window appears, so it does not flash in the wrong colours. A portal that is slow
    // to start reports the value with its first change signal instead.
    let answer = portal.as_ref().and_then(|portal| {
        portal
            .call_sync(
                "Read",
                Some(&(NAMESPACE, KEY).to_variant()),
                gio::DBusCallFlags::NONE,
                500,
                gio::Cancellable::NONE,
            )
            .ok()
    });
    let dark = answer.and_then(|answer| prefers_dark(answer.child_value(0)));
    apply(dark.unwrap_or(fallback));

    if let Some(portal) = portal {
        portal.connect_local("g-signal", false, move |values| {
            // proxy, sender, signal, parameters
            let (signal, parameters) = (
                values.get(2)?.get::<String>().ok()?,
                values.get(3)?.get::<glib::Variant>().ok()?,
            );
            if signal == "SettingChanged"
                && parameters.n_children() == 3
                && parameters.child_value(0).str() == Some(NAMESPACE)
                && parameters.child_value(1).str() == Some(KEY)
            {
                apply(prefers_dark(parameters.child_value(2)).unwrap_or(fallback));
            }
            None
        });
        // Signals stop with the proxy, and the app listens for as long as it runs.
        std::mem::forget(portal);
    }
}

#[cfg(test)]
mod tests {
    use super::prefers_dark;
    use gtk::glib::variant::ToVariant;

    #[test]
    fn reads_wrapped_portal_answers() {
        let wrap = |value: u32| value.to_variant().to_variant().to_variant();
        assert_eq!(prefers_dark(wrap(1)), Some(true));
        assert_eq!(prefers_dark(wrap(2)), Some(false));
        assert_eq!(prefers_dark(wrap(0)), None);
        assert_eq!(prefers_dark("dark".to_variant()), None);
    }
}
