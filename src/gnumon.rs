use std::{
    collections::VecDeque,
    fs,
    io::{self, ErrorKind, Read},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{fs::MetadataExt, net::UnixStream},
    },
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

/// The most output one sample consumes. This only bounds the time spent on a CLI that
/// writes faster than it is read.
const MAX_READ: usize = 256 * 1024;
/// Room for the rows written between two samples.
const BACKLOG: libc::c_int = 1024 * 1024;

/// How much game time the frame rate averages over, in seconds, like the native one.
const WINDOW: f64 = 1.;

/// What the last sample found, for the diagnostics view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Fault {
    #[default]
    NoData,
    /// The CLI could not be started.
    Unavailable,
    /// The game has not created GNUMON's capture ring.
    NoRing,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Health {
    pub fault: Fault,
    /// When the current game process last produced a frame rate.
    pub last_ok: Option<Instant>,
    /// Whether the last sample returned a frame rate.
    pub ok: bool,
}

#[derive(Default)]
pub struct Gnumon {
    health: Health,
    child: Option<Child>,
    output: Option<UnixStream>,
    pid: Option<u32>,
    /// The ring file the CLI was started on.
    ring: Option<(u64, u64)>,
    buffer: Vec<u8>,
    column: Option<usize>,
    /// When the last row was read.
    latest: Option<Instant>,
    /// Seconds each frame of the last [`WINDOW`] took. The CLI reports every frame on its own,
    /// and single frames vary far too much to show.
    recent: VecDeque<f64>,
    retry: Option<Instant>,
}

impl Gnumon {
    pub fn health(&self) -> Health {
        self.health
    }

    pub fn sample(&mut self, path: &Path, pid: Option<u32>) -> Option<f64> {
        let fps = self.read(path, pid);
        self.health.ok = fps.is_some();
        fps
    }

    fn read(&mut self, path: &Path, pid: Option<u32>) -> Option<f64> {
        if self.pid != pid
            || self
                .child
                .as_mut()
                .is_some_and(|c| c.try_wait().ok().flatten().is_some())
        {
            self.stop();
        }
        let pid = pid?;
        let ring = fs::metadata(format!("/dev/shm/gnumon_ring_{pid}"))
            .ok()
            .filter(fs::Metadata::is_file)
            .map(|m| (m.dev(), m.ino()));
        if ring.is_none() {
            if self.child.is_some() {
                self.stop();
            }
            self.health.fault = Fault::NoRing;
            return None;
        }
        // A game that sets up Vulkan again replaces its ring, and the CLI would keep reading the
        // old one, which never changes again.
        if self.child.is_some() && self.ring != ring {
            self.stop();
            self.retry = None;
        }
        if self.health.fault == Fault::NoRing {
            self.health.fault = Fault::NoData;
        }
        if self.child.is_none() && self.retry.is_none_or(|t| t <= Instant::now()) {
            self.retry = Some(Instant::now() + Duration::from_secs(2));
            let Ok((child, output)) = start(path, pid) else {
                self.health.fault = Fault::Unavailable;
                return None;
            };
            self.health.fault = Fault::NoData;
            self.pid = Some(pid);
            self.ring = ring;
            self.child = Some(child);
            self.output = Some(output);
        }
        let output = self.output.as_mut()?;
        let mut bytes = [0u8; 16384];
        // Drain the socket: leaving rows behind makes the reading lag and eventually blocks the CLI.
        let mut total = 0;
        while total < MAX_READ {
            match output.read(&mut bytes) {
                Ok(0) => break,
                Ok(n) => {
                    self.buffer.extend_from_slice(&bytes[..n]);
                    total += n;
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => (),
                Err(_) => {
                    self.stop();
                    return None;
                }
            }
        }
        if let Some(end) = self.buffer.iter().rposition(|b| *b == b'\n') {
            for line in self.buffer[..end].split(|b| *b == b'\n') {
                let Ok(line) = std::str::from_utf8(line) else {
                    continue;
                };
                let columns = || line.trim_end().split(',');
                if let Some(index) = columns().position(|col| col.trim_matches('"') == "FPS") {
                    self.column = Some(index);
                    continue;
                }
                if let Some(fps) = self
                    .column
                    .and_then(|i| columns().nth(i))
                    .and_then(|col| col.trim_matches('"').parse::<f64>().ok())
                    .filter(|n| n.is_finite() && *n > 0.)
                {
                    self.recent.push_back(1. / fps);
                    self.latest = Some(Instant::now());
                    self.health.last_ok = Some(Instant::now());
                }
            }
            self.buffer.drain(..=end);
        }
        if self.buffer.len() > 65536 {
            self.buffer.clear();
        }
        let mut total: f64 = self.recent.iter().sum();
        while let Some(oldest) = self.recent.front()
            && total - oldest >= WINDOW
        {
            total -= oldest;
            self.recent.pop_front();
        }
        self.latest
            .filter(|t| t.elapsed() <= Duration::from_secs(3))
            .map(|_| self.recent.len() as f64 / total)
    }

    pub fn stop(&mut self) {
        if let Some(child) = self.child.take() {
            crate::system::reap(child);
        }
        self.output = None;
        self.pid = None;
        self.latest = None;
        self.recent.clear();
        // The fault stays: a failed start leaves no child, and the next sample stops again.
        self.health.last_ok = None;
        self.column = None;
        self.buffer.clear();
    }
}
/// Starts the CLI with its output on a socket rather than a pipe. Linux limits the pipe memory of
/// each user, and a running Wine game can use all of it: new pipes then hold 8 KiB instead of 64,
/// less than the CLI writes between two samples of a fast game, so it would stall.
fn start(path: &Path, pid: u32) -> io::Result<(Child, UnixStream)> {
    let (output, writer) = UnixStream::pair()?;
    // Read without blocking the GTK event loop.
    output.set_nonblocking(true)?;
    let size = BACKLOG;
    // The kernel lowers this to its own limit, which is still more than such a pipe.
    unsafe {
        libc::setsockopt(
            writer.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&raw const size).cast(),
            size_of_val(&size) as libc::socklen_t,
        );
    }
    let child = Command::new(path)
        .args(["--pid", &pid.to_string(), "--output_stdout"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(OwnedFd::from(writer))
        .spawn()?;
    Ok((child, output))
}

impl Drop for Gnumon {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::Gnumon;
    use std::{
        fs::{self, File},
        os::unix::fs::PermissionsExt,
        time::{Duration, Instant},
    };

    #[test]
    fn a_replaced_ring_restarts_the_cli() {
        // Any other process will do: the other test uses this one.
        let mut game = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = game.id();
        let ring = format!("/dev/shm/gnumon_ring_{pid}");
        File::create(&ring).unwrap();
        let mut gnumon = Gnumon::default();
        let script = std::env::temp_dir().join(format!("vitals-ring-{pid}"));
        fs::write(&script, "#!/bin/sh\nexec sleep 30\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let cli = script.as_path();
        // See the other test for why the first start can take a few attempts.
        let start = Instant::now();
        while gnumon.child.is_none() && start.elapsed() < Duration::from_secs(10) {
            gnumon.retry = None;
            gnumon.sample(cli, Some(pid));
            std::thread::sleep(Duration::from_millis(10));
        }
        let first = gnumon.child.as_ref().unwrap().id();
        gnumon.sample(cli, Some(pid));
        assert_eq!(gnumon.child.as_ref().unwrap().id(), first);
        // The old file still exists under another name, so its inode cannot be used again.
        let old = format!("{ring}_old");
        fs::rename(&ring, &old).unwrap();
        File::create(&ring).unwrap();
        gnumon.sample(cli, Some(pid));
        let second = gnumon.child.as_ref().unwrap().id();
        gnumon.stop();
        let _ = game.kill();
        let _ = game.wait();
        let _ = fs::remove_file(ring);
        let _ = fs::remove_file(old);
        let _ = fs::remove_file(&script);
        assert_ne!(second, first);
    }

    #[test]
    fn one_sample_drains_a_backlog_larger_than_one_read() {
        let ring = format!("/dev/shm/gnumon_ring_{}", std::process::id());
        let _ = fs::remove_file(&ring);
        File::create(&ring).unwrap();
        let mut gnumon = Gnumon::default();
        let script = std::env::temp_dir().join(format!("vitals-gnumon-{}", std::process::id()));
        fs::write(
            &script,
            "#!/bin/sh\necho FPS,pad\ni=1\nwhile [ $i -le 320 ]; do [ $i -le 100 ] && f=50 || f=200; printf '%d,%0100d\\n' $f 0; i=$((i+1)); done\nexec sleep 30\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let pid = Some(std::process::id());
        // Start the CLI, let every row (over 32 KB) reach the socket, then sample once. Another
        // test's fork can briefly hold the script open for writing, which delays the start.
        let start = Instant::now();
        while gnumon.child.is_none() && start.elapsed() < Duration::from_secs(10) {
            gnumon.retry = None;
            gnumon.sample(&script, pid);
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(700));
        let fps = gnumon.sample(&script, pid);
        gnumon.stop();
        let _ = fs::remove_file(ring);
        let _ = fs::remove_file(script);
        // The last second only holds the 200 FPS rows at the end of the backlog.
        assert_eq!(fps.map(f64::round), Some(200.));
    }
}
