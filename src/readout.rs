//! How one metric's text becomes widgets in each HUD style.
//!
//! Readings arrive as one line whose parts are two spaces apart, in the order of the metric's
//! enabled fields. The classic style prints that line, the others dim its units.

use crate::config::Metric;
use gtk::{DrawingArea, Label, Orientation, glib, prelude::*};
use std::{cell::Cell, fmt::Write as _, rc::Rc};

/// Room for a metric's name, and between it and a bar.
pub const NAME: i32 = 64;
const GAP: i32 = 12;
/// What the stylesheet pads the body with, left and right together.
const PADDING: i32 = 32;
/// Units next to normal numbers, and next to the large ones above the bars.
const SMALL: &str = "88%";
const SMALL_IN_LEAD: &str = "62%";
pub struct Readout {
    label: Label,
    /// Whether units are dimmed; the classic style prints the line as it is.
    rich: bool,
    bar: Option<(DrawingArea, Rc<Cell<f64>>)>,
    /// A strip sits beside other readings, so it must not move them whenever a digit changes.
    steady: bool,
    /// The size of units, as Pango markup.
    small: &'static str,
    shown: String,
}

fn label(class: &str, align: f32) -> Label {
    let label = Label::new(None);
    label.set_xalign(align);
    label.add_css_class(class);
    label
}

fn has_bar(metric: Metric) -> bool {
    matches!(
        metric,
        Metric::Gpu | Metric::Vram | Metric::Cpu | Metric::Ram
    )
}

impl Readout {
    pub fn label(&self) -> &Label {
        &self.label
    }

    /// The classic row's value.
    pub fn plain(label: Label) -> Self {
        Self {
            rich: false,
            ..Self::rich(label)
        }
    }

    /// A value whose units are dimmed.
    pub fn rich(label: Label) -> Self {
        Self {
            label,
            rich: true,
            bar: None,
            steady: false,
            small: SMALL,
            shown: String::new(),
        }
    }

    /// Fills `row`, which already holds the name, with a bar and the value at the far end.
    pub fn in_row(row: &gtk::Box, metric: Metric, width: i32) -> Self {
        let bar = has_bar(metric).then(|| {
            let fraction = Rc::new(Cell::new(f64::NAN));
            let meter = meter(Rc::clone(&fraction));
            meter.set_size_request(((width - PADDING - NAME) / 4).clamp(40, 180), 4);
            meter.set_margin_end(GAP);
            row.append(&meter);
            (meter, fraction)
        });
        let value = label("metric-value", 1.);
        value.set_hexpand(true);
        row.append(&value);
        Self {
            bar,
            ..Self::rich(value)
        }
    }

    /// One entry of the strip.
    pub fn in_strip(row: &gtk::Box) -> Self {
        let value = label("metric-value", 0.);
        row.append(&value);
        Self {
            steady: true,
            ..Self::rich(value)
        }
    }

    /// One of the large numbers above the bars.
    pub fn in_lead(row: &gtk::Box) -> Self {
        Self {
            small: SMALL_IN_LEAD,
            ..Self::in_strip(row)
        }
    }

    pub fn set(&mut self, text: &str) {
        if self.shown == text {
            return;
        }
        self.shown = text.to_owned();
        if let Some((meter, fraction)) = &self.bar {
            fraction.set(load(text).unwrap_or(f64::NAN));
            meter.queue_draw();
        }
        if !self.rich {
            self.label.set_text(text);
            return;
        }
        self.label.set_markup(&markup(text, self.small));
        if self.steady {
            let (_, natural, _, _) = self.label.measure(Orientation::Horizontal, -1);
            if natural > self.label.width_request() {
                self.label.set_size_request(natural, -1);
            }
        }
    }
}

/// What the strip keeps of a line: the load and temperature, or the amount without its total.
pub fn brief(metric: Metric, text: &str) -> String {
    match metric {
        Metric::Gpu | Metric::Cpu => {
            let parts: Vec<_> = text
                .split("  ")
                .filter(|part| part.contains('%') && !part.starts_with('F') || part.ends_with("°C"))
                .collect();
            if parts.is_empty() {
                // Only other fields are on, so those are what matters here.
                text.into()
            } else {
                parts.join("  ")
            }
        }
        Metric::Vram | Metric::Ram => {
            let part = text.split("  ").next().unwrap_or_default();
            match part.split_once(" / ") {
                Some((used, total)) => {
                    let unit = total.rsplit(' ').next().unwrap_or_default();
                    format!("{used} {unit}")
                }
                None => part.into(),
            }
        }
        _ => text.into(),
    }
}

/// The share of its maximum that a line starts with: `98%` or `5.9 / 8.0 GiB`.
fn load(text: &str) -> Option<f64> {
    let part = text.split("  ").next()?;
    let fraction = if let Some((used, total)) = part.split_once(" / ") {
        let total: f64 = total.split(' ').next()?.parse().ok()?;
        used.parse::<f64>().ok()? / total
    } else {
        part.split_once('%')?.0.parse::<f64>().ok()? / 100.
    };
    fraction.is_finite().then(|| fraction.clamp(0., 1.))
}

/// Numbers in full, and everything that only explains them smaller and dimmed.
fn markup(text: &str, small: &str) -> String {
    let mut out = String::new();
    for (index, part) in text.split("  ").enumerate() {
        if index > 0 {
            out.push_str("   ");
        }
        // `P95 80`, `↓ 17K/s`: a name before the number, which may contain digits itself.
        let named = part
            .split_once(' ')
            .filter(|(name, _)| !name.starts_with(|c: char| c.is_ascii_digit() || c == '-'));
        let (name, rest) = named.map_or(("", part), |(name, rest)| (name, rest));
        if !name.is_empty() {
            dim(&mut out, small, name);
            out.push(' ');
        }
        let (value, total) = match rest.split_once(" / ") {
            Some((value, total)) => (value, Some(total)),
            None => (rest, None),
        };
        let mut rest = value;
        while !rest.is_empty() {
            let number = |c: char| c.is_ascii_digit() || matches!(c, '.' | ':' | '-' | '—');
            let bright = rest.starts_with(number);
            let end = rest
                .find(|c: char| number(c) != bright)
                .unwrap_or(rest.len());
            let (run, after) = rest.split_at(end);
            if bright {
                out.push_str(run);
            } else {
                // `2115MHz` reads better with a little air; `98%` and `62°C` belong together.
                if !out.is_empty() && run.starts_with(|c: char| c.is_ascii_alphabetic()) {
                    out.push('\u{2009}');
                }
                dim(&mut out, small, run);
            }
            rest = after;
        }
        if let Some(total) = total {
            out.push(' ');
            if total.contains(' ') {
                dim(&mut out, small, &format!("/ {total}"));
            } else {
                // `76 / 304` are two readings, not an amount and its limit.
                dim(&mut out, small, "/");
                out.push(' ');
                out.push_str(&glib::markup_escape_text(total));
            }
        }
    }
    out
}

fn dim(out: &mut String, small: &str, text: &str) {
    let _ = write!(
        out,
        "<span alpha=\"65%\" weight=\"500\" size=\"{small}\">{}</span>",
        glib::markup_escape_text(text)
    );
}

/// A thin bar in the widget's CSS colour; nothing at all without a reading.
fn meter(fraction: Rc<Cell<f64>>) -> DrawingArea {
    let meter = DrawingArea::new();
    meter.set_valign(gtk::Align::Center);
    meter.add_css_class("meter");
    meter.set_draw_func(move |area, cr, width, height| {
        let fraction = fraction.get();
        if fraction.is_nan() {
            return;
        }
        let color = area.color();
        let (width, height) = (f64::from(width), f64::from(height));
        for (share, alpha) in [(1., 0.2), (fraction, 1.)] {
            cr.set_source_rgba(
                f64::from(color.red()),
                f64::from(color.green()),
                f64::from(color.blue()),
                alpha * f64::from(color.alpha()),
            );
            cr.rectangle(0., 0., (width * share).round(), height);
            let _ = cr.fill();
        }
    });
    meter
}

#[cfg(test)]
mod tests {
    use super::{brief, load, markup};
    use crate::config::Metric;

    /// The text of `markup` with the dimmed runs in brackets.
    fn plain(text: &str) -> String {
        markup(text, "88%")
            .replace("<span alpha=\"65%\" weight=\"500\" size=\"88%\">", "[")
            .replace("</span>", "]")
            .replace('\u{2009}', "")
    }

    #[test]
    fn only_the_numbers_stand_out() {
        for (text, want) in [
            ("98%  62°C  2115MHz", "98[%]   62[°C]   2115[MHz]"),
            ("40% proc", "40[% proc]"),
            ("5.9 / 8.0 GiB  7401MHz", "5.9 [/ 8.0 GiB]   7401[MHz]"),
            ("↓ 17K/s  ↑ 1.6M/s", "[↓] 17[K/s]   [↑] 1.6[M/s]"),
            ("P95 80  LOW --", "[P95] 80   [LOW] --"),
            ("SW 0.1 / 4.0 GiB", "[SW] 0.1 [/ 4.0 GiB]"),
            ("76 / 304", "76 [/] 304"),
            ("—  --°C", "—   --[°C]"),
            ("1:02:03", "1:02:03"),
            ("--", "--"),
        ] {
            assert_eq!(plain(text), want, "{text}");
        }
        assert!(markup("a<b", "88%").contains("&lt;"));
    }

    #[test]
    fn bars_need_a_known_share() {
        assert_eq!(load("98%  62°C"), Some(0.98));
        assert_eq!(load("40% proc"), Some(0.4));
        assert_eq!(load("2.0 / 8.0 GiB  7401MHz"), Some(0.25));
        for unknown in ["--", "--%  59°C", "—  62°C", "62°C", "0.0 / 0.0 GiB", ""] {
            assert_eq!(load(unknown), None, "{unknown}");
        }
    }

    #[test]
    fn the_strip_keeps_the_essentials() {
        let gpu = "98%  62°C  2115MHz  242W  F45%";
        assert_eq!(brief(Metric::Gpu, gpu), "98%  62°C");
        assert_eq!(brief(Metric::Gpu, "2115MHz  242W"), "2115MHz  242W");
        assert_eq!(brief(Metric::Ram, "21.8 / 30.4 GiB  +SW 1.0G"), "21.8 GiB");
        assert_eq!(brief(Metric::Vram, "--"), "--");
        assert_eq!(brief(Metric::Network, "↓ 1K/s"), "↓ 1K/s");
    }
}
