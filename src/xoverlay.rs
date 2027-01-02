//! The HUD on compositors without layer-shell, which in practice means GNOME.
//!
//! Mutter offers a Wayland client no way to place a window or to keep it above a fullscreen game.
//! Through Xwayland it does: an override-redirect window is drawn above every other window, sits
//! where its owner puts it, never takes focus and honours its input shape. So without layer-shell
//! the HUD process restarts on GDK's X11 backend and positions the window itself.

use gtk::{Window, gdk, glib, glib::translate::ToGlibPtr, prelude::*};
use std::{
    cell::{Cell, RefCell},
    ffi::{c_ulong, c_void},
    os::unix::process::CommandExt,
    rc::Rc,
    time::Duration,
};
use x11rb::{
    connection::Connection,
    protocol::{
        randr::ConnectionExt as _,
        xproto::{
            AtomEnum, ChangeWindowAttributesAux, ConfigureWindowAux, ConnectionExt as _, StackMode,
        },
    },
    rust_connection::RustConnection,
};

/// Follows changes of size, monitor and focus that arrive without a signal.
const FOLLOW: Duration = Duration::from_millis(250);

unsafe extern "C" {
    // From libgtk-4, which is linked already.
    fn gdk_x11_surface_get_xid(surface: *mut c_void) -> c_ulong;
}

fn is_x11(display: &gdk::Display) -> bool {
    display.type_().name() == "GdkX11Display"
}

/// Whether GDK draws through X11, so the HUD needs an [`XOverlay`].
pub fn active() -> bool {
    gdk::Display::default().is_some_and(|display| is_x11(&display))
}

/// Restarts this process on the X11 backend if the Wayland compositor lacks layer-shell and offers
/// Xwayland. Returns otherwise, including when that is impossible; the HUD then says why.
pub fn choose_backend() {
    if gtk::init().is_err() || active() || gtk4_layer_shell::is_supported() {
        return;
    }
    if std::env::var_os("DISPLAY").is_none_or(|display| display.is_empty()) {
        return;
    }
    let Ok(executable) = std::env::current_exe() else {
        return;
    };
    // Replaces the process, so systemd and the caller keep watching the same one.
    let error = std::process::Command::new(executable)
        .args(std::env::args_os().skip(1))
        .env("GDK_BACKEND", "x11")
        .exec();
    eprintln!("Cannot restart on Xwayland: {error}");
}

/// Where the HUD belongs: a corner of the monitor and the distance from it in logical pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Placement {
    pub corner: u32,
    pub x: i32,
    pub y: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

impl Placement {
    /// The top left corner of a window of `size` on `monitor`, all in device pixels.
    fn origin(self, monitor: Rect, size: (i32, i32), scale: i32) -> (i32, i32) {
        let (x, y) = (self.x * scale, self.y * scale);
        (
            if self.corner % 2 == 1 {
                monitor.x + monitor.width - size.0 - x
            } else {
                monitor.x + x
            },
            if self.corner >= 2 {
                monitor.y + monitor.height - size.1 - y
            } else {
                monitor.y + y
            },
        )
    }
}

type Placed = Box<dyn Fn((i32, i32))>;

pub struct XOverlay {
    connection: RustConnection,
    root: u32,
    active_window: u32,
    xid: u32,
    window: glib::WeakRef<Window>,
    placement: Cell<Placement>,
    /// Told the window's position on its monitor, in logical pixels.
    placed: RefCell<Option<Placed>>,
    follower: RefCell<Option<glib::SourceId>>,
}

impl XOverlay {
    /// Takes over a window that has not been shown yet. Call only if [`active`].
    pub fn attach(window: &Window) -> Option<Rc<Self>> {
        WidgetExt::realize(window);
        let surface = window.surface()?;
        if !surface.type_().name().starts_with("GdkX11") {
            return None;
        }
        // SAFETY: the type was just checked, and the surface outlives the call.
        let xid = u32::try_from(unsafe {
            let pointer: *mut gdk::ffi::GdkSurface = surface.to_glib_none().0;
            gdk_x11_surface_get_xid(pointer.cast())
        })
        .ok()?;
        let (connection, screen) = x11rb::connect(None).ok()?;
        let root = connection.setup().roots.get(screen)?.root;
        let active_window = connection
            .intern_atom(false, b"_NET_ACTIVE_WINDOW")
            .ok()?
            .reply()
            .ok()?
            .atom;
        // GTK creates the window on its own connection; make sure the server has it.
        surface.display().sync();
        connection
            .change_window_attributes(xid, &ChangeWindowAttributesAux::new().override_redirect(1))
            .ok()?
            .check()
            .ok()?;
        let overlay = Rc::new(Self {
            connection,
            root,
            active_window,
            xid,
            window: window.downgrade(),
            placement: Cell::default(),
            placed: RefCell::default(),
            follower: RefCell::default(),
        });
        let weak = Rc::downgrade(&overlay);
        window.connect_map(move |window| {
            let Some(overlay) = weak.upgrade() else {
                return;
            };
            overlay.place();
            let weak = Rc::downgrade(&overlay);
            let source = glib::timeout_add_local(FOLLOW, move || {
                let Some(overlay) = weak.upgrade() else {
                    return glib::ControlFlow::Break;
                };
                overlay.place();
                glib::ControlFlow::Continue
            });
            if let Some(old) = overlay.follower.borrow_mut().replace(source) {
                old.remove();
            }
            if let Some(surface) = window.surface() {
                let weak = Rc::downgrade(&overlay);
                // A new size moves a HUD anchored to the right or the bottom.
                surface.connect_layout(move |_, _, _| {
                    if let Some(overlay) = weak.upgrade() {
                        let weak = Rc::downgrade(&overlay);
                        glib::idle_add_local_once(move || {
                            if let Some(overlay) = weak.upgrade() {
                                overlay.place();
                            }
                        });
                    }
                });
            }
        });
        let weak = Rc::downgrade(&overlay);
        window.connect_unmap(move |_| {
            if let Some(overlay) = weak.upgrade()
                && let Some(source) = overlay.follower.borrow_mut().take()
            {
                source.remove();
            }
        });
        Some(overlay)
    }

    pub fn on_placed(&self, placed: impl Fn((i32, i32)) + 'static) {
        *self.placed.borrow_mut() = Some(Box::new(placed));
    }

    pub fn set_placement(&self, placement: Placement) {
        self.placement.set(placement);
        self.place();
    }

    fn place(&self) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        if !window.is_mapped() {
            return;
        }
        let scale = window.scale_factor().max(1);
        let Some((monitor, origin)) = self.target(scale) else {
            return;
        };
        let values = ConfigureWindowAux::new()
            .x(origin.0)
            .y(origin.1)
            // Other override-redirect windows, such as menus, may have appeared since.
            .stack_mode(StackMode::ABOVE);
        if self.connection.configure_window(self.xid, &values).is_err()
            || self.connection.flush().is_err()
        {
            return;
        }
        if let Some(placed) = &*self.placed.borrow() {
            placed((
                (origin.0 - monitor.x) / scale,
                (origin.1 - monitor.y) / scale,
            ));
        }
    }

    fn target(&self, scale: i32) -> Option<(Rect, (i32, i32))> {
        let size = self.connection.get_geometry(self.xid).ok()?.reply().ok()?;
        let monitor = self.monitor()?;
        let size = (size.width.into(), size.height.into());
        Some((monitor, self.placement.get().origin(monitor, size, scale)))
    }

    /// The monitor of the focused X11 window, which is where a Wine or Proton game is, and
    /// otherwise the primary one.
    fn monitor(&self) -> Option<Rect> {
        let monitors = self
            .connection
            .randr_get_monitors(self.root, true)
            .ok()?
            .reply()
            .ok()?
            .monitors;
        let rects = monitors.iter().map(|m| {
            let rect = Rect {
                x: m.x.into(),
                y: m.y.into(),
                width: m.width.into(),
                height: m.height.into(),
            };
            (rect, m.primary)
        });
        let focused = self.focused_centre().and_then(|(x, y)| {
            rects.clone().find(|(r, _)| {
                (r.x..r.x + r.width).contains(&x) && (r.y..r.y + r.height).contains(&y)
            })
        });
        focused
            .or_else(|| rects.clone().find(|(_, primary)| *primary))
            .or_else(|| rects.clone().next())
            .map(|(rect, _)| rect)
    }

    fn focused_centre(&self) -> Option<(i32, i32)> {
        let window = self
            .connection
            .get_property(false, self.root, self.active_window, AtomEnum::WINDOW, 0, 1)
            .ok()?
            .reply()
            .ok()?
            .value32()?
            .next()
            .filter(|&window| window != x11rb::NONE)?;
        let size = self.connection.get_geometry(window).ok()?.reply().ok()?;
        let position = self
            .connection
            .translate_coordinates(
                window,
                self.root,
                (size.width / 2) as i16,
                (size.height / 2) as i16,
            )
            .ok()?
            .reply()
            .ok()?;
        Some((position.dst_x.into(), position.dst_y.into()))
    }
}

impl Drop for XOverlay {
    fn drop(&mut self) {
        if let Some(source) = self.follower.get_mut().take() {
            source.remove();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Placement, Rect};

    #[test]
    fn every_corner_keeps_its_distance_on_its_monitor() {
        let monitor = Rect {
            x: 1000,
            y: 100,
            width: 1920,
            height: 1080,
        };
        let at = |corner, scale| {
            Placement {
                corner,
                x: 16,
                y: 8,
            }
            .origin(monitor, (400, 200), scale)
        };
        assert_eq!(at(0, 1), (1016, 108));
        assert_eq!(at(1, 1), (2504, 108));
        assert_eq!(at(2, 1), (1016, 972));
        assert_eq!(at(3, 1), (2504, 972));
        assert_eq!(at(3, 2), (2488, 964), "margins are logical pixels");
    }
}
