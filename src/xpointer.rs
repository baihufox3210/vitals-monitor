//! The pointer as X11 sees it, for games running under Xwayland.
//!
//! A game that clips the cursor to its window (Wine's `ClipCursor`) makes Xwayland confine the
//! Wayland pointer to the game's surface. The compositor then keeps the pointer out of every other
//! surface, so the HUD never gets an `enter` and its input region becomes an obstacle the cursor
//! stops at. Xwayland still knows where the pointer is while it is over an X11 window, and any X11
//! client may ask.
//!
//! The queries run on their own thread, so a stuck X server cannot delay the HUD. There is only
//! ever one thread, and it reports changes only.

use futures_channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use std::{
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};
use x11rb::{
    connection::Connection,
    protocol::{randr::ConnectionExt as _, xproto::ConnectionExt as _},
    rust_connection::RustConnection,
};

const POLL: Duration = Duration::from_millis(50);
/// How often to look for an X server, and for changed monitors.
const REFRESH: Duration = Duration::from_secs(5);

/// Whether the pointer is over the body, or `None` if it is not over an X11 window and X11
/// therefore does not know where it is.
pub type Seen = Option<bool>;

/// The body's place on its output, as fractions of the output's size: X11 and Wayland may use
/// different scales.
#[derive(Clone, Debug, PartialEq)]
pub struct Area {
    pub output: String,
    pub left: f64,
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
}

/// An X11 monitor in root window coordinates.
#[derive(Clone, Debug, PartialEq)]
struct Monitor {
    name: String,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl Area {
    fn contains(&self, monitors: &[Monitor], x: i16, y: i16) -> Option<bool> {
        let monitor = monitors
            .iter()
            .find(|m| m.name == self.output)
            .or(match monitors {
                [only] => Some(only),
                _ => None,
            })?;
        let x = (f64::from(x) - monitor.x) / monitor.width;
        let y = (f64::from(y) - monitor.y) / monitor.height;
        Some(x >= self.left && x < self.right && y >= self.top && y < self.bottom)
    }
}

#[derive(Default)]
struct State {
    /// What to watch; nothing while the HUD does not hide on hover.
    area: Option<Area>,
    /// Changes whenever watching starts, so that the first answer is always reported.
    epoch: u64,
    closed: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits for something to watch; `None` once the HUD is gone.
    fn next(&self) -> Option<(Area, u64)> {
        let mut state = self.lock();
        loop {
            if state.closed {
                return None;
            }
            if let Some(area) = &state.area {
                return Some((area.clone(), state.epoch));
            }
            state = self
                .changed
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

pub struct Watcher {
    shared: Arc<Shared>,
}

impl Watcher {
    /// Starts idle. Without a thread nothing is ever reported, which leaves the Wayland events.
    pub fn new() -> (Self, UnboundedReceiver<Seen>) {
        let shared = Arc::new(Shared::default());
        let (reports, inbox) = unbounded();
        let watched = Arc::clone(&shared);
        let _ = std::thread::Builder::new()
            .name("vitals-pointer".into())
            .spawn(move || run(&watched, &reports));
        (Self { shared }, inbox)
    }

    pub fn watch(&self, area: Option<Area>) {
        let mut state = self.shared.lock();
        if state.area == area {
            return;
        }
        if state.area.is_none() {
            state.epoch += 1;
        }
        state.area = area;
        self.shared.changed.notify_one();
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.shared.lock().closed = true;
        self.shared.changed.notify_one();
    }
}

struct Server {
    connection: RustConnection,
    root: u32,
    monitors: Vec<Monitor>,
    refreshed: Instant,
}

impl Server {
    fn connect() -> Option<Self> {
        // Compositors start Xwayland on the first connection; do not be the one who causes that.
        if !xwayland_runs() {
            return None;
        }
        let (connection, screen) = x11rb::connect(None).ok()?;
        let root = connection.setup().roots.get(screen)?.root;
        let mut server = Self {
            connection,
            root,
            monitors: Vec::new(),
            refreshed: Instant::now(),
        };
        server.refresh()?;
        Some(server)
    }

    fn refresh(&mut self) -> Option<()> {
        let reply = self.connection.randr_get_monitors(self.root, true).ok()?;
        let mut monitors = Vec::new();
        for m in reply.reply().ok()?.monitors {
            let name = self.connection.get_atom_name(m.name).ok()?.reply().ok()?;
            if m.width > 0 && m.height > 0 {
                monitors.push(Monitor {
                    name: String::from_utf8_lossy(&name.name).into_owned(),
                    x: m.x.into(),
                    y: m.y.into(),
                    width: m.width.into(),
                    height: m.height.into(),
                });
            }
        }
        self.monitors = monitors;
        self.refreshed = Instant::now();
        Some(())
    }

    /// The outer `None` means the connection is lost.
    fn look(&mut self, area: &Area) -> Option<Seen> {
        if self.refreshed.elapsed() >= REFRESH {
            self.refresh()?;
        }
        let pointer = self.connection.query_pointer(self.root).ok()?;
        let pointer = pointer.reply().ok()?;
        // Xwayland reports no child window while the pointer is over a Wayland surface; the
        // coordinates are then left over from the last X11 window.
        if !pointer.same_screen || pointer.child == x11rb::NONE {
            return Some(None);
        }
        Some(area.contains(&self.monitors, pointer.root_x, pointer.root_y))
    }
}

fn xwayland_runs() -> bool {
    std::fs::read_dir("/proc").is_ok_and(|entries| {
        entries.flatten().any(|entry| {
            entry
                .file_name()
                .as_encoded_bytes()
                .first()
                .is_some_and(u8::is_ascii_digit)
                && std::fs::read(entry.path().join("comm")).is_ok_and(|comm| comm == b"Xwayland\n")
        })
    })
}

fn run(shared: &Shared, reports: &UnboundedSender<Seen>) {
    let mut server: Option<Server> = None;
    let mut attempted: Option<Instant> = None;
    let mut last = None;
    while let Some((area, epoch)) = shared.next() {
        if server.is_none() && attempted.is_none_or(|t| t.elapsed() >= REFRESH) {
            attempted = Some(Instant::now());
            server = Server::connect();
        }
        let seen = server.as_mut().and_then(|server| server.look(&area));
        if seen.is_none() {
            server = None;
        }
        let report = (epoch, seen.flatten());
        if last != Some(report) {
            last = Some(report);
            if reports.unbounded_send(report.1).is_err() {
                return;
            }
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::{Area, Monitor};

    fn monitor(name: &str, x: f64, width: f64, height: f64) -> Monitor {
        Monitor {
            name: name.into(),
            x,
            y: 0.,
            width,
            height,
        }
    }

    fn area(output: &str) -> Area {
        Area {
            output: output.into(),
            left: 0.25,
            top: 0.,
            right: 0.5,
            bottom: 0.5,
        }
    }

    #[test]
    fn the_body_is_found_on_its_own_output_at_any_scale() {
        let monitors = [
            monitor("DP-1", 0., 1000., 1000.),
            monitor("DP-2", 1000., 4000., 2000.),
        ];
        let body = area("DP-2");
        assert_eq!(body.contains(&monitors, 2000, 0), Some(true));
        assert_eq!(body.contains(&monitors, 2999, 999), Some(true));
        assert_eq!(body.contains(&monitors, 3000, 0), Some(false), "right edge");
        assert_eq!(body.contains(&monitors, 2000, 1000), Some(false), "below");
        assert_eq!(body.contains(&monitors, 300, 0), Some(false), "other one");
    }

    #[test]
    fn an_unknown_output_is_only_assumed_when_there_is_one() {
        let one = [monitor("XWAYLAND0", 0., 1000., 1000.)];
        assert_eq!(area("DP-1").contains(&one, 300, 0), Some(true));
        let two = [one[0].clone(), monitor("XWAYLAND1", 1000., 1000., 1000.)];
        assert_eq!(area("DP-1").contains(&two, 300, 0), None);
        assert_eq!(area("DP-1").contains(&[], 300, 0), None);
    }
}
