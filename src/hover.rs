//! Hover-to-hide for the HUD layer surface.
//!
//! Wayland gives a client no global pointer position, only `enter`/`leave` for its own input
//! region. The HUD therefore uses its body as the only input region and treats a surface `enter`,
//! or motion after one, as "the pointer is over the body now". A `leave` alone proves nothing, as
//! our own input-region changes also produce it, so it never shows the body by itself.
//!
//! Compositors differ in when they re-pick pointer focus. Some do it as soon as the region changes;
//! others only on motion, so a region that closes and reopens around a resting pointer yields no
//! `leave` and no new `enter`, just motion later. Hence motion counts like an `enter`, and focus
//! that was never taken away counts as an answered probe.
//!
//! Once hidden, the body is transparent and click-through, so the pointer leaving it cannot be
//! observed. Recovery is bounded by probing: after a short delay the transparent body accepts
//! input again. If the pointer has focus by the end of the probe window, it is still there and the
//! body goes back to click-through with a longer delay. Otherwise the body is shown.
//!
//! Probing trade-offs, all bounded by [`PROBE_DELAYS`] and [`PROBE_WINDOW`]:
//! - While the pointer rests over the hidden body, each probe briefly moves pointer focus from the
//!   window below to the HUD and back (one leave/enter pair for the game, at most every 2 s).
//! - A click in that short interval lands on the HUD instead of the window below.
//! - If the pointer's whereabouts are unknown the body is shown, and any motion over it hides it
//!   again. Showing is the safe failure direction.
//!
//! None of this works while a game confines the pointer to its window, because the compositor then
//! withholds it from the HUD. Over X11 windows the position therefore comes from [`crate::xpointer`], and
//! the body stays click-through all the time: no probes, and no obstacle for a confined pointer.

use crate::xpointer::{Area, Seen, Watcher};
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

/// Lets a moved or resized surface reach the compositor before asking where it is.
const SETTLE: Duration = Duration::from_millis(100);
/// A panel that appears or goes away moves the HUD without telling it.
const RELOCATE: Duration = Duration::from_secs(5);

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
    /// The pointer is over an X11 window and its position is known: always click-through.
    Tracked { over: bool },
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
            Self::Tracked { over } => (false, !over),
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
            Self::Off | Self::Shown | Self::Tracked { .. } => None,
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
    /// The surface has pointer focus: entered, and not left since.
    inside: bool,
    phase: Phase,
}

impl Machine {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            mapped: false,
            inside: false,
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
        self.inside = false;
        self.settle(Phase::rest(self.active()))
    }

    /// The body was replaced, so whatever was known about the pointer no longer applies.
    /// A position known from X11 does not depend on the body.
    pub fn reset(&mut self) -> bool {
        if matches!(self.phase, Phase::Tracked { .. }) {
            return false;
        }
        self.settle(Phase::rest(self.active()))
    }

    pub fn enter(&mut self) -> bool {
        self.inside = self.mapped;
        self.active() && self.settle(self.phase.entered())
    }

    /// Motion without focus is a synthetic event at an outdated position.
    pub fn motion(&mut self) -> bool {
        self.inside && self.enter()
    }

    /// Only remembered: showing the body is left to the probe.
    pub fn leave(&mut self) -> bool {
        self.inside = false;
        false
    }

    /// What X11 knows about the pointer. Once it is over a Wayland surface again, the events take
    /// over: a hidden body first asks whether the pointer is still there.
    pub fn track(&mut self, seen: Seen) -> bool {
        if !self.active() {
            return false;
        }
        let next = match (seen, self.phase) {
            (Some(over), _) => {
                self.inside = false;
                Phase::Tracked { over }
            }
            (None, Phase::Tracked { over: true }) => Phase::Probing { probes: 0 },
            (None, Phase::Tracked { over: false }) => Phase::Shown,
            (None, phase) => phase,
        };
        self.settle(next)
    }

    pub fn elapse(&mut self) -> bool {
        let next = match self.phase {
            // Focus never left, so there was no `enter` to wait for.
            Phase::Probing { .. } if self.inside => self.phase.entered(),
            phase => phase.elapsed(),
        };
        self.active() && self.settle(next)
    }
}

type Rect = (i32, i32, i32, i32);

/// Larger than any output, yet safe for compositors that add it to other coordinates.
const FAR: i32 = 1 << 16;

/// The body as a part of its output. A compositor that does not keep popups on the output answers
/// with a position beyond it, which says nothing.
fn place(
    output: String,
    (width, height): (i32, i32),
    (left, top): (i32, i32),
    (x, y, w, h): Rect,
) -> Option<Area> {
    if !(0..width).contains(&left) || !(0..height).contains(&top) {
        return None;
    }
    let (width, height) = (f64::from(width), f64::from(height));
    Some(Area {
        output,
        left: f64::from(left + x) / width,
        top: f64::from(top + y) / height,
        right: f64::from(left + x + w) / width,
        bottom: f64::from(top + y + h) / height,
    })
}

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
    /// The frame-clock layout handler of the current mapping.
    layout: RefCell<Option<(gdk::FrameClock, glib::SignalHandlerId)>>,
    /// Where the surface is on its output, once known.
    origin: Cell<Option<(i32, i32)>>,
    /// Runs [`Self::locate`] next.
    locator: RefCell<Option<glib::SourceId>>,
    /// The popup whose position is being awaited.
    popup: RefCell<Option<gdk::Surface>>,
    watcher: Watcher,
}

impl Hover {
    pub fn attach(window: &Window, body: &impl IsA<Widget>, enabled: bool) -> Rc<Self> {
        let (watcher, mut reports) = Watcher::new();
        let hover = Rc::new(Self {
            window: window.downgrade(),
            body: body.as_ref().downgrade(),
            machine: Cell::new(Machine::new(enabled)),
            bounds: Cell::new(None),
            published: Cell::new(None),
            timer: RefCell::default(),
            layout: RefCell::default(),
            origin: Cell::new(None),
            locator: RefCell::default(),
            popup: RefCell::default(),
            watcher,
        });
        let weak = Rc::downgrade(&hover);
        glib::spawn_future_local(async move {
            while let Ok(seen) = reports.recv().await {
                let Some(hover) = weak.upgrade() else { return };
                hover.update(|m| m.track(seen));
            }
        });
        // The motion controller reports pointer focus on the surface; the body is the only input
        // region, so an `enter` or motion means the pointer is over it.
        let motion = gtk::EventControllerMotion::new();
        motion.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(&hover);
        motion.connect_enter(move |_, _, _| {
            if let Some(hover) = weak.upgrade() {
                hover.update(Machine::enter);
            }
        });
        let weak = Rc::downgrade(&hover);
        motion.connect_motion(move |_, _, _| {
            if let Some(hover) = weak.upgrade() {
                hover.update(Machine::motion);
            }
        });
        let weak = Rc::downgrade(&hover);
        motion.connect_leave(move |_| {
            if let Some(hover) = weak.upgrade() {
                hover.update(Machine::leave);
            }
        });
        window.add_controller(motion);
        // GTK 4 has no size-allocate signal. The frame clock's layout phase runs after the window
        // has allocated every child, so the region and the new buffer share the frame's commit.
        let weak = Rc::downgrade(&hover);
        window.connect_map(move |window| {
            let Some(hover) = weak.upgrade() else {
                return;
            };
            // GTK may reuse the wl_surface across hide/remap, but the compositor-side state is
            // renegotiated on map, so forget what was published earlier.
            hover.published.set(None);
            hover.update(|m| m.set_mapped(true));
            // Exactly one layout handler per map: it is disconnected again on unmap.
            hover.disconnect_layout();
            if let Some(clock) = window.surface().map(|s| s.frame_clock()) {
                let weak = Rc::downgrade(&hover);
                let id = clock.connect_layout(move |_| {
                    if let Some(hover) = weak.upgrade() {
                        let before = hover.bounds.get();
                        hover.measure();
                        if hover.bounds.get() != before {
                            hover.locate_in(SETTLE);
                        }
                        hover.publish(true);
                    }
                });
                *hover.layout.borrow_mut() = Some((clock, id));
            }
            hover.measure();
            hover.publish(false);
            hover.locate_in(SETTLE);
        });
        let weak = Rc::downgrade(&hover);
        window.connect_unmap(move |_| {
            if let Some(hover) = weak.upgrade() {
                hover.disconnect_layout();
                hover.update(|m| m.set_mapped(false));
                hover.published.set(None);
                hover.forget_place();
            }
        });
        hover
    }

    fn disconnect_layout(&self) {
        if let Some((clock, id)) = self.layout.borrow_mut().take() {
            clock.disconnect(id);
        }
    }

    /// Captures the body allocation in surface coordinates.
    fn measure(&self) {
        let (Some(window), Some(body)) = (self.window.upgrade(), self.body.upgrade()) else {
            return;
        };
        let bounds = body.compute_bounds(&window).map(|rect| {
            let (x, y) = (rect.x().floor() as i32, rect.y().floor() as i32);
            (
                x,
                y,
                (rect.x() + rect.width()).ceil() as i32 - x,
                (rect.y() + rect.height()).ceil() as i32 - y,
            )
        });
        self.bounds
            .set(bounds.filter(|&(_, _, w, h)| w > 0 && h > 0));
    }

    pub fn set_enabled(self: &Rc<Self>, enabled: bool) {
        let before = self.machine.get().active();
        self.update(|m| m.set_enabled(enabled));
        let active = self.machine.get().active();
        if active && !before {
            self.locate_in(SETTLE);
        } else if !active {
            self.forget_place();
        }
    }

    /// The body was rebuilt and may have moved to another corner.
    pub fn reset(self: &Rc<Self>) {
        self.update(Machine::reset);
        self.locate_in(SETTLE);
    }

    fn forget_place(&self) {
        if let Some(source) = self.locator.borrow_mut().take() {
            source.remove();
        }
        self.close_popup();
        self.origin.set(None);
        self.watcher.watch(None);
    }

    fn close_popup(&self) {
        let popup = self.popup.borrow_mut().take();
        if let Some(popup) = popup {
            popup.destroy();
            // GDK drops the reference it gave out on creation itself when destroying a surface.
            std::mem::forget(popup);
        }
    }

    fn locate_in(self: &Rc<Self>, delay: Duration) {
        if !self.machine.get().active() {
            return;
        }
        let weak = Rc::downgrade(self);
        let source = glib::timeout_add_local_once(delay, move || {
            if let Some(hover) = weak.upgrade() {
                hover.locator.borrow_mut().take();
                hover.locate();
                hover.locate_in(RELOCATE);
            }
        });
        if let Some(old) = self.locator.borrow_mut().replace(source) {
            old.remove();
        }
    }

    /// Finds out where the surface is on its output, which Wayland does not tell: panels push it
    /// by an amount the HUD cannot know. A popup is kept on the output, though, and its position
    /// relative to the HUD is reported. One requested far beyond the top left corner ends up in
    /// that corner. It never gets any content, so nothing appears on the screen.
    fn locate(self: &Rc<Self>) {
        // An X11 window knows where it is, and reports it through `placed`.
        if crate::xoverlay::active() {
            self.watch();
            return;
        }
        self.close_popup();
        let Some(parent) = self.window.upgrade().and_then(|window| window.surface()) else {
            return;
        };
        let surface = gdk::Surface::new_popup(&parent, false);
        let Some(popup) = surface.downcast_ref::<gdk::Popup>() else {
            return;
        };
        let layout = gdk::PopupLayout::new(
            &gdk::Rectangle::new(0, 0, 1, 1),
            gdk::Gravity::NorthWest,
            gdk::Gravity::NorthWest,
        );
        layout.set_offset(-FAR, -FAR);
        layout.set_anchor_hints(gdk::AnchorHints::SLIDE);
        let weak = Rc::downgrade(self);
        surface.connect_layout(move |surface, _, _| {
            let (Some(hover), Some(popup)) = (weak.upgrade(), surface.downcast_ref::<gdk::Popup>())
            else {
                return;
            };
            hover
                .origin
                .set(Some((-popup.position_x(), -popup.position_y())));
            hover.watch();
            // Not from within its own signal handler.
            let weak = Rc::downgrade(&hover);
            let surface = surface.clone();
            glib::idle_add_local_once(move || {
                if let Some(hover) = weak.upgrade()
                    && hover.popup.borrow().as_ref() == Some(&surface)
                {
                    hover.close_popup();
                }
            });
        });
        popup.present(1, 1, &layout);
        *self.popup.borrow_mut() = Some(surface);
    }

    /// The X11 HUD was put at `origin` on its output.
    pub fn placed(&self, origin: (i32, i32)) {
        if self.origin.replace(Some(origin)) != Some(origin) {
            self.watch();
        }
    }

    /// Tells the watcher where the body is now, if that is known.
    fn watch(&self) {
        let area = self.machine.get().active().then(|| self.area()).flatten();
        self.watcher.watch(area);
    }

    fn area(&self) -> Option<Area> {
        let surface = self.window.upgrade()?.surface()?;
        let monitor = surface.display().monitor_at_surface(&surface)?;
        let size = monitor.geometry();
        place(
            monitor.connector().map(Into::into).unwrap_or_default(),
            (size.width(), size.height()),
            self.origin.get()?,
            self.bounds.get()?,
        )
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
        let Some(surface) = window.surface() else {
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
        // An empty input region makes the surface click-through.
        let shape = match region {
            Some((x, y, w, h)) => {
                cairo::Region::create_rectangle(&cairo::RectangleInt::new(x, y, w, h))
            }
            None => cairo::Region::create(),
        };
        surface.set_input_region(Some(&shape));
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
        self.forget_place();
    }
}

#[cfg(test)]
mod tests {
    use super::{FAR, Machine, PROBE_DELAYS, PROBE_WINDOW, Phase, Surface, place};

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
        assert_eq!(Phase::Tracked { over: false }.surface(), s(false, true));
        assert_eq!(Phase::Tracked { over: true }.surface(), s(false, false));
    }

    #[test]
    fn a_position_from_x11_needs_no_events_or_probes() {
        let mut m = mapped(true);
        assert!(m.track(Some(false)));
        assert!(!m.phase().surface().input, "no obstacle");
        assert!(m.track(Some(true)));
        assert_eq!(m.phase().timer(), None);
        assert!(!m.enter(), "late event from before the region closed");
        assert!(!m.reset(), "a rebuild does not move the pointer");
        assert_eq!(m.phase(), Phase::Tracked { over: true });
        assert!(m.track(Some(false)));
        assert!(m.phase().surface().opaque);
    }

    #[test]
    fn events_take_over_when_the_pointer_leaves_x11() {
        let mut m = mapped(true);
        assert!(!m.track(None));
        m.track(Some(false));
        assert!(m.track(None));
        assert_eq!(m.phase(), Phase::Shown);
        m.enter();
        m.track(Some(true));
        assert!(m.track(None));
        assert_eq!(m.phase(), Phase::Probing { probes: 0 }, "still hidden");
        assert!(m.elapse());
        assert_eq!(m.phase(), Phase::Shown, "nobody answered");
        m.set_enabled(false);
        assert!(!m.track(Some(true)));
        assert_eq!(m.phase(), Phase::Off);
    }

    #[test]
    fn the_body_is_placed_relative_to_its_output() {
        let at = |origin| place("DP-1".into(), (1000, 500), origin, (0, 0, 200, 100));
        let area = at((100, 50)).expect("on the output");
        assert_eq!((area.left, area.top), (0.1, 0.1));
        assert_eq!((area.right, area.bottom), (0.3, 0.3));
        assert_eq!(at((FAR, FAR)), None, "popup was not kept on the output");
        assert_eq!(at((-1, 0)), None);
    }

    #[test]
    fn enter_hides_and_probes_back_when_the_pointer_is_gone() {
        let mut m = mapped(true);
        assert_eq!(m.phase(), Phase::Shown);
        assert!(m.enter());
        assert_eq!(m.phase(), Phase::Hidden { probes: 0 });
        assert_eq!(m.phase().timer(), Some(PROBE_DELAYS[0]));
        assert!(!m.leave(), "leaving alone does not show the body");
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
        m.leave();
        m.elapse();
        m.elapse();
        assert_eq!(m.phase(), Phase::Shown);
        m.enter();
        assert_eq!(m.phase(), Phase::Hidden { probes: 0 });
    }

    #[test]
    fn focus_that_never_left_answers_probes_without_an_enter() {
        let mut m = mapped(true);
        m.enter();
        for round in 0..5_u8 {
            assert_eq!(m.phase(), Phase::Hidden { probes: round });
            m.elapse();
            assert!(m.elapse(), "resting pointer, no events at all");
        }
        m.leave();
        m.elapse();
        m.elapse();
        assert_eq!(m.phase(), Phase::Shown);
    }

    #[test]
    fn motion_hides_a_body_shown_under_the_pointer() {
        let mut m = mapped(true);
        assert!(!m.motion(), "no focus: outdated position");
        m.enter();
        // A rebuild shows the body while the pointer is still on it; no new enter follows.
        assert!(m.reset());
        assert_eq!(m.phase(), Phase::Shown);
        assert!(m.motion());
        assert_eq!(m.phase(), Phase::Hidden { probes: 0 });
        assert!(!m.motion(), "click-through: nothing to change");
        m.elapse();
        assert!(m.motion(), "answers the probe early");
        assert_eq!(m.phase(), Phase::Hidden { probes: 1 });
        // Focus does not outlive the mapping.
        m.set_mapped(false);
        m.set_mapped(true);
        assert!(!m.motion());
        assert_eq!(m.phase(), Phase::Shown);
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
