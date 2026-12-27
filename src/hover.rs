//! Hover-to-hide for the HUD layer surface.
//!
//! Wayland gives a client no global pointer position, only `enter`/`leave` for its own input
//! region. The HUD therefore uses its body as the only input region and treats a surface `enter`
//! as the single trustworthy signal ("the pointer is over the body now"); `leave` and crossing
//! coordinates are ignored because they are also produced by our own input-region changes.
//!
//! Once hidden, the body is transparent and click-through, so the pointer leaving it cannot be
//! observed. Recovery is bounded by probing: after a short delay the transparent body accepts
//! input again. If the compositor reports an `enter` within the probe window, the pointer is still
//! there and the body goes back to click-through with a longer delay. Otherwise the body is shown.
//!
//! Probing trade-offs, all bounded by [`PROBE_DELAYS`] and [`PROBE_WINDOW`]:
//! - While the pointer rests over the hidden body, each probe briefly moves pointer focus from the
//!   window below to the HUD and back (one leave/enter pair for the game, at most every 2 s).
//! - A click in that short interval lands on the HUD instead of the window below.
//! - Compositors that only re-pick pointer focus on motion never answer a probe for a stationary
//!   pointer, so the HUD reappears under it until the next motion hides it again. Showing is the
//!   safe failure direction.

use gtk::{Widget, Window, cairo, gdk, glib, prelude::*};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

/// Delay before each successive probe while the pointer keeps answering them.
pub const PROBE_DELAYS: [Duration; 4] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_millis(1000),
    Duration::from_millis(2000),
];
/// How long a probe waits for the compositor to report the pointer before showing the body.
pub const PROBE_WINDOW: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Hover hiding is disabled or the surface is unmapped: opaque and click-through.
    Off,
    /// Opaque; the body accepts pointer input so an `enter` can hide it.
    Shown,
    /// The pointer was over the body: transparent and click-through until the next probe.
    Hidden { probes: u8 },
    /// Transparent, but the body briefly accepts input to learn whether the pointer stayed.
    Probing { probes: u8 },
}

/// What the compositor should see for a phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Surface {
    pub input: bool,
    pub opaque: bool,
}

impl Phase {
    pub fn surface(self) -> Surface {
        let (input, opaque) = match self {
            Self::Off => (false, true),
            Self::Shown => (true, true),
            Self::Hidden { .. } => (false, false),
            Self::Probing { .. } => (true, false),
        };
        Surface { input, opaque }
    }

    /// The single timer that must be pending while this phase lasts.
    pub fn timer(self) -> Option<Duration> {
        match self {
            Self::Hidden { probes } => {
                Some(PROBE_DELAYS[usize::from(probes).min(PROBE_DELAYS.len() - 1)])
            }
            Self::Probing { .. } => Some(PROBE_WINDOW),
            Self::Off | Self::Shown => None,
        }
    }

    fn entered(self) -> Self {
        match self {
            Self::Shown => Self::Hidden { probes: 0 },
            Self::Probing { probes } => Self::Hidden {
                probes: probes.saturating_add(1),
            },
            // No input region: a late enter from before the region changed carries no news.
            other => other,
        }
    }

    fn elapsed(self) -> Self {
        match self {
            Self::Hidden { probes } => Self::Probing { probes },
            Self::Probing { .. } => Self::Shown,
            other => other,
        }
    }

    fn rest(active: bool) -> Self {
        if active { Self::Shown } else { Self::Off }
    }
}

/// Display-independent hover state. Every method reports whether the phase changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Machine {
    enabled: bool,
    mapped: bool,
    phase: Phase,
}

impl Machine {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            mapped: false,
            phase: Phase::Off,
        }
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    fn active(&self) -> bool {
        self.enabled && self.mapped
    }

    fn settle(&mut self, next: Phase) -> bool {
        std::mem::replace(&mut self.phase, next) != next
    }

    pub fn set_enabled(&mut self, enabled: bool) -> bool {
        if std::mem::replace(&mut self.enabled, enabled) == enabled {
            return false;
        }
        self.settle(Phase::rest(self.active()))
    }

    pub fn set_mapped(&mut self, mapped: bool) -> bool {
        if std::mem::replace(&mut self.mapped, mapped) == mapped {
            return false;
        }
        self.settle(Phase::rest(self.active()))
    }

    /// The body was replaced, so whatever was known about the pointer no longer applies.
    pub fn reset(&mut self) -> bool {
        self.settle(Phase::rest(self.active()))
    }

    pub fn enter(&mut self) -> bool {
        self.active() && self.settle(self.phase.entered())
    }

    pub fn elapse(&mut self) -> bool {
        self.active() && self.settle(self.phase.elapsed())
    }
}

type Rect = (i32, i32, i32, i32);

/// GTK side of [`Machine`]: owns the probe timer and publishes input region plus opacity.
pub struct Hover {
    window: glib::WeakRef<Window>,
    body: glib::WeakRef<Widget>,
    machine: Cell<Machine>,
    /// The body allocation in surface coordinates, captured during layout.
    bounds: Cell<Option<Rect>>,
    /// What was last handed to GDK for the current `wl_surface`.
    published: Cell<Option<(Option<Rect>, bool)>>,
    timer: RefCell<Option<glib::SourceId>>,
}

impl Hover {
    pub fn attach(window: &Window, body: &impl IsA<Widget>, enabled: bool) -> Rc<Self> {
        let hover = Rc::new(Self {
            window: window.downgrade(),
            body: body.as_ref().downgrade(),
            machine: Cell::new(Machine::new(enabled)),
            bounds: Cell::new(None),
            published: Cell::new(None),
            timer: RefCell::default(),
        });
        window.add_events(gdk::EventMask::ENTER_NOTIFY_MASK);
        let weak = Rc::downgrade(&hover);
        window.connect_enter_notify_event(move |_, event| {
            if let Some(hover) = weak.upgrade()
                && is_pointer_arrival(event)
            {
                hover.update(Machine::enter);
            }
            glib::Propagation::Proceed
        });
        let weak = Rc::downgrade(&hover);
        let weak_window = window.downgrade();
        body.as_ref().connect_size_allocate(move |body, _| {
            if let (Some(hover), Some(window)) = (weak.upgrade(), weak_window.upgrade()) {
                // Size-allocate runs in the layout phase, so the region and the new buffer share
                // the frame's commit.
                let bounds = body
                    .translate_coordinates(&window, 0, 0)
                    .map(|(x, y)| (x, y, body.allocated_width(), body.allocated_height()));
                hover.bounds.set(bounds);
                hover.publish(true);
            }
        });
        // The window's own handler runs after its class handler has resized the GDK surface and
        // allocated every child, so this is the last word before the frame commits.
        let weak = Rc::downgrade(&hover);
        window.connect_size_allocate(move |_, _| {
            if let Some(hover) = weak.upgrade() {
                hover.publish(true);
            }
        });
        let weak = Rc::downgrade(&hover);
        window.connect_map(move |_| {
            if let Some(hover) = weak.upgrade() {
                // GTK creates a new wl_surface for every map, so nothing published earlier holds.
                hover.published.set(None);
                hover.update(|m| m.set_mapped(true));
                hover.publish(false);
            }
        });
        let weak = Rc::downgrade(&hover);
        window.connect_unmap(move |_| {
            if let Some(hover) = weak.upgrade() {
                hover.update(|m| m.set_mapped(false));
                hover.published.set(None);
            }
        });
        hover
    }

    pub fn set_enabled(self: &Rc<Self>, enabled: bool) {
        self.update(|m| m.set_enabled(enabled));
    }

    pub fn reset(self: &Rc<Self>) {
        self.update(Machine::reset);
    }

    fn update(self: &Rc<Self>, step: impl FnOnce(&mut Machine) -> bool) {
        let mut machine = self.machine.get();
        let changed = step(&mut machine);
        self.machine.set(machine);
        if !changed {
            return;
        }
        if let Some(timer) = self.timer.borrow_mut().take() {
            timer.remove();
        }
        if let Some(delay) = machine.phase().timer() {
            let weak = Rc::downgrade(self);
            let source = glib::timeout_add_local_once(delay, move || {
                if let Some(hover) = weak.upgrade() {
                    // The source is finished; forget it so nothing tries to remove it again.
                    hover.timer.borrow_mut().take();
                    hover.update(Machine::elapse);
                }
            });
            *self.timer.borrow_mut() = Some(source);
        }
        self.publish(false);
    }

    /// Pushes the current phase to the compositor. `layout` is set while GTK is allocating the
    /// window: the region then rides along with the frame already being drawn, and it is
    /// reapplied unconditionally because GDK drops its input region whenever the surface is
    /// reshaped (a resize commit then carries `set_input_region(nil)`, i.e. full input).
    fn publish(&self, layout: bool) {
        let (Some(window), Some(body)) = (self.window.upgrade(), self.body.upgrade()) else {
            return;
        };
        let Some(surface) = window.window() else {
            return;
        };
        let target = self.machine.get().phase().surface();
        // Without a known allocation, stay click-through rather than guess.
        let region = self.bounds.get().filter(|_| target.input);
        let state = (region, target.opaque);
        let changed = self.published.replace(Some(state)) != Some(state);
        if !changed && !layout {
            return;
        }
        // Non-interactive phases also set pass-through, a separate flag that survives reshaping.
        surface.set_pass_through(!target.input);
        let shape = match region {
            Some((x, y, w, h)) => {
                cairo::Region::create_rectangle(&cairo::RectangleInt::new(x, y, w, h))
            }
            None => cairo::Region::create(),
        };
        surface.input_shape_combine_region(&shape, 0, 0);
        if changed {
            body.set_opacity(if target.opaque { 1. } else { 0. });
            if !layout {
                // GDK's Wayland backend sends the input region with the next frame's commit.
                window.queue_draw();
            }
        }
    }
}

impl Drop for Hover {
    fn drop(&mut self) {
        if let Some(timer) = self.timer.get_mut().take() {
            timer.remove();
        }
    }
}

fn is_pointer_arrival(event: &gdk::EventCrossing) -> bool {
    event.detail() != gdk::NotifyType::Inferior
        && !matches!(
            event.mode(),
            gdk::CrossingMode::GtkGrab
                | gdk::CrossingMode::GtkUngrab
                | gdk::CrossingMode::StateChanged
        )
}

#[cfg(test)]
mod tests {
    use super::{Machine, PROBE_DELAYS, PROBE_WINDOW, Phase, Surface};

    fn mapped(enabled: bool) -> Machine {
        let mut machine = Machine::new(enabled);
        machine.set_mapped(true);
        machine
    }

    #[test]
    fn surfaces_match_phases() {
        let s = |input, opaque| Surface { input, opaque };
        assert_eq!(Phase::Off.surface(), s(false, true));
        assert_eq!(Phase::Shown.surface(), s(true, true));
        assert_eq!(Phase::Hidden { probes: 0 }.surface(), s(false, false));
        assert_eq!(Phase::Probing { probes: 0 }.surface(), s(true, false));
    }

    #[test]
    fn enter_hides_and_probes_back_when_the_pointer_is_gone() {
        let mut m = mapped(true);
        assert_eq!(m.phase(), Phase::Shown);
        assert!(m.enter());
        assert_eq!(m.phase(), Phase::Hidden { probes: 0 });
        assert_eq!(m.phase().timer(), Some(PROBE_DELAYS[0]));
        assert!(m.elapse());
        assert_eq!(m.phase(), Phase::Probing { probes: 0 });
        assert_eq!(m.phase().timer(), Some(PROBE_WINDOW));
        assert!(m.elapse());
        assert_eq!(m.phase(), Phase::Shown);
        assert_eq!(m.phase().timer(), None);
    }

    #[test]
    fn answered_probes_back_off_to_a_bounded_delay() {
        let mut m = mapped(true);
        m.enter();
        for round in 0..10_u8 {
            assert_eq!(m.phase(), Phase::Hidden { probes: round });
            let expected = PROBE_DELAYS[usize::from(round).min(PROBE_DELAYS.len() - 1)];
            assert_eq!(m.phase().timer(), Some(expected));
            m.elapse();
            assert!(m.enter(), "pointer still over the body");
        }
        assert_eq!(
            m.phase().timer(),
            Some(*PROBE_DELAYS.last().unwrap()),
            "recovery latency stays bounded"
        );
        // A fresh hover after the pointer left starts from the shortest delay again.
        m.elapse();
        m.elapse();
        assert_eq!(m.phase(), Phase::Shown);
        m.enter();
        assert_eq!(m.phase(), Phase::Hidden { probes: 0 });
    }

    #[test]
    fn enter_without_an_input_region_is_ignored() {
        let mut m = mapped(true);
        m.enter();
        assert!(!m.enter(), "late enter while click-through");
        assert_eq!(m.phase(), Phase::Hidden { probes: 0 });
    }

    #[test]
    fn disabled_and_preview_stay_opaque_and_click_through() {
        let mut m = mapped(false);
        assert_eq!(m.phase(), Phase::Off);
        assert!(!m.enter());
        assert!(!m.elapse());
        assert_eq!(m.phase(), Phase::Off);
        // Preview turns hiding off while hidden.
        let mut m = mapped(true);
        m.enter();
        assert!(m.set_enabled(false));
        assert_eq!(m.phase(), Phase::Off);
        assert_eq!(m.phase().timer(), None);
        assert!(m.set_enabled(true));
        assert_eq!(m.phase(), Phase::Shown);
        assert!(!m.set_enabled(true));
    }

    #[test]
    fn unmap_and_rebuild_forget_the_hidden_state() {
        let mut m = mapped(true);
        m.enter();
        assert!(m.set_mapped(false));
        assert_eq!(m.phase(), Phase::Off);
        assert!(!m.elapse(), "a stale probe timer cannot act while unmapped");
        assert!(m.set_mapped(true));
        assert_eq!(m.phase(), Phase::Shown);

        m.enter();
        m.elapse();
        assert_eq!(m.phase(), Phase::Probing { probes: 0 });
        assert!(m.reset());
        assert_eq!(m.phase(), Phase::Shown);
        assert!(!m.reset());
    }

    #[test]
    fn nothing_happens_before_the_first_map() {
        let mut m = Machine::new(true);
        assert_eq!(m.phase(), Phase::Off);
        assert!(!m.enter());
        assert!(!m.reset());
        assert_eq!(m.phase(), Phase::Off);
    }
}
