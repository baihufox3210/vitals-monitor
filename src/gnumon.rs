use std::{
    fs,
    io::{ErrorKind, Read},
    os::fd::AsRawFd,
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

/// The most output one sample consumes. A pipe holds 64 KiB, so this only bounds the time spent on
/// a CLI that writes faster than it is read.
const MAX_READ: usize = 256 * 1024;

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
    pid: Option<u32>,
    buffer: Vec<u8>,
    column: Option<usize>,
    latest: Option<(Instant, f64)>,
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
        if !fs::metadata(format!("/dev/shm/gnumon_ring_{pid}")).is_ok_and(|m| m.is_file()) {
            if self.child.is_some() {
                self.stop();
            }
            self.health.fault = Fault::NoRing;
            return None;
        }
        if self.health.fault == Fault::NoRing {
            self.health.fault = Fault::NoData;
        }
        if self.child.is_none() && self.retry.is_none_or(|t| t <= Instant::now()) {
            self.retry = Some(Instant::now() + Duration::from_secs(2));
            let Ok(child) = Command::new(path)
                .args(["--pid", &pid.to_string(), "--output_stdout"])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
            else {
                self.health.fault = Fault::Unavailable;
                return None;
            };
            let Some(fd) = child.stdout.as_ref().map(AsRawFd::as_raw_fd) else {
                crate::system::reap(child);
                self.health.fault = Fault::Unavailable;
                return None;
            };
            // ChildStdout owns this descriptor. Read without blocking the GTK event loop.
            if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } == -1 {
                crate::system::reap(child);
                self.health.fault = Fault::Unavailable;
                return None;
            }
            self.health.fault = Fault::NoData;
            self.pid = Some(pid);
            self.child = Some(child);
        }
        let output = self.child.as_mut()?.stdout.as_mut()?;
        let mut bytes = [0u8; 16384];
        // Drain the pipe: leaving rows behind makes the reading lag and eventually blocks the CLI.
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
                    self.latest = Some((Instant::now(), fps));
                    self.health.last_ok = Some(Instant::now());
                }
            }
            self.buffer.drain(..=end);
        }
        if self.buffer.len() > 65536 {
            self.buffer.clear();
        }
        self.latest
            .filter(|(t, _)| t.elapsed() <= Duration::from_secs(3))
            .map(|(_, fps)| fps)
    }

    pub fn stop(&mut self) {
        if let Some(child) = self.child.take() {
            crate::system::reap(child);
        }
        self.pid = None;
        self.latest = None;
        // The fault stays: a failed start leaves no child, and the next sample stops again.
        self.health.last_ok = None;
        self.column = None;
        self.buffer.clear();
    }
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
    fn one_sample_drains_a_backlog_larger_than_one_read() {
        let ring = format!("/dev/shm/gnumon_ring_{}", std::process::id());
        let _ = fs::remove_file(&ring);
        File::create(&ring).unwrap();
        let mut gnumon = Gnumon::default();
        let script = std::env::temp_dir().join(format!("vitals-gnumon-{}", std::process::id()));
        fs::write(
            &script,
            "#!/bin/sh\necho FPS,pad\ni=1\nwhile [ $i -le 400 ]; do printf '%d,%0100d\\n' $i 0; i=$((i+1)); done\nexec sleep 30\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();

        let pid = Some(std::process::id());
        // Start the CLI, let every row (over 40 KB) reach the pipe, then sample once. Another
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
        assert_eq!(fps, Some(400.));
    }
}
