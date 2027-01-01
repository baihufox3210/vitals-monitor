//! Keeps the frame timing log from growing without bound, if the user asked for that.
//!
//! The module that writes the log only ever appends, across all sessions of the game. This is the
//! one place where a file of the game's is changed, so it only happens when nothing has the file
//! open. A write lease makes that certain: the kernel grants it only then, and holds up whoever
//! opens the file until it is given back.

use std::{
    fs::{self, File},
    io,
    os::{
        fd::AsRawFd,
        unix::fs::{FileExt, OpenOptionsExt},
    },
    path::Path,
    time::Duration,
};

const MIB: u64 = 1024 * 1024;
/// How much of the end stays, at most: about a quarter of an hour of play.
const KEEP: u64 = 10 * MIB;
/// A file written more recently may belong to a program that reopens it for every write.
const IDLE: Duration = Duration::from_secs(30);
/// Every session starts with this, so a file that begins with it is a frame timing log.
const SESSION: &[u8] = b"==== session";
/// Takes the place of what was removed, and keeps the file recognisable.
const MARK: &[u8] = b"# ==== session  older entries removed by Vitals Monitor\n";

/// From `asm-generic/fcntl.h`; the libc crate does not define it.
const F_SETSIG: libc::c_int = 10;

struct Lease<'a>(&'a File);

impl<'a> Lease<'a> {
    /// `None` while anyone else has the file open.
    fn take(file: &'a File) -> io::Result<Option<Self>> {
        let fd = file.as_raw_fd();
        // The kernel announces a waiting opener with SIGIO, which would end the process. SIGURG is
        // ignored by default, and trimming is too short to be worth interrupting.
        // SAFETY: plain calls on a descriptor that `file` keeps open.
        unsafe {
            if libc::fcntl(fd, F_SETSIG, libc::SIGURG) == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::fcntl(fd, libc::F_SETLEASE, libc::F_WRLCK) == -1 {
                let error = io::Error::last_os_error();
                return if error.kind() == io::ErrorKind::WouldBlock {
                    Ok(None)
                } else {
                    Err(error)
                };
            }
        }
        Ok(Some(Self(file)))
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        // SAFETY: as above.
        unsafe { libc::fcntl(self.0.as_raw_fd(), libc::F_SETLEASE, libc::F_UNLCK) };
    }
}

/// Cuts a log larger than `limit_mb` down to its end. Returns the size before and after, or `None`
/// if there was nothing to do or the file is in use.
pub fn trim(path: &Path, limit_mb: u32) -> io::Result<Option<(u64, u64)>> {
    let limit = u64::from(limit_mb) * MIB;
    trim_to(path, limit, KEEP.min(limit / 2), IDLE)
}

fn trim_to(path: &Path, limit: u64, keep: u64, idle: Duration) -> io::Result<Option<(u64, u64)>> {
    let due = |meta: &fs::Metadata| {
        meta.is_file()
            && meta.len() > limit
            && meta
                .modified()
                .is_ok_and(|at| at.elapsed().is_ok_and(|age| age >= idle))
    };
    match fs::metadata(path) {
        Ok(meta) if due(&meta) => (),
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => return Ok(None),
    }
    let file = File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    let Some(_lease) = Lease::take(&file)? else {
        return Ok(None);
    };
    // Only now is it certain that nobody changes the file.
    let meta = file.metadata()?;
    if !due(&meta) {
        return Ok(None);
    }
    let mut head = [0; 256];
    let read = file.read_at(&mut head, 0)?;
    if head[0] != b'#' || !head[..read].windows(SESSION.len()).any(|w| w == SESSION) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a frame timing log",
        ));
    }

    let len = meta.len();
    let mut buffer = vec![0; 256 * 1024];
    let mut from = len - keep.min(len);
    // Start with a whole line.
    let read = file.read_at(&mut buffer, from)?;
    from += buffer[..read]
        .iter()
        .position(|b| *b == b'\n')
        .map_or(read, |i| i + 1) as u64;
    if from <= MARK.len() as u64 {
        return Ok(None);
    }
    // Moved within the file, which needs no space and keeps its identity and permissions. The
    // target stays behind the source, so nothing is overwritten before it was read.
    file.write_all_at(MARK, 0)?;
    let mut to = MARK.len() as u64;
    while from < len {
        let read = file.read_at(&mut buffer, from)?;
        if read == 0 {
            break;
        }
        file.write_all_at(&buffer[..read], to)?;
        from += read as u64;
        to += read as u64;
    }
    file.set_len(to)?;
    // The entries are as old as before; a fresh date would make them look live.
    file.set_modified(meta.modified()?)?;
    Ok(Some((len, to)))
}

#[cfg(test)]
mod tests {
    use super::{MARK, trim_to};
    use std::{
        fs::{self, File},
        io,
        path::{Path, PathBuf},
        time::{Duration, SystemTime},
    };

    const AGE: Duration = Duration::from_secs(60);

    struct Log(PathBuf);

    impl Log {
        /// In shared memory, as not every file system supports leases.
        fn new(name: &str, text: &str) -> Self {
            let path = PathBuf::from(format!(
                "/dev/shm/vitals-trim-{name}-{}",
                std::process::id()
            ));
            fs::write(&path, text).unwrap();
            let log = Self(path);
            log.age(AGE);
            log
        }

        fn age(&self, age: Duration) {
            let file = File::options().write(true).open(&self.0).unwrap();
            file.set_modified(SystemTime::now() - age).unwrap();
        }

        /// Another test's fork can briefly keep a closed file open.
        fn trim(&self, limit: u64, keep: u64) -> io::Result<Option<(u64, u64)>> {
            for _ in 0..50 {
                let result = trim_to(&self.0, limit, keep, AGE / 2);
                if !matches!(result, Ok(None)) {
                    return result;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None)
        }

        fn text(&self) -> String {
            fs::read_to_string(&self.0).unwrap()
        }
    }

    impl Drop for Log {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    fn rows(from: u32, to: u32) -> String {
        (from..to)
            .map(|i| format!("{i:6} {}.000 8.000\n", i * 8))
            .collect()
    }

    fn log() -> String {
        format!("#\n# ==== session  pid 1\n{}", rows(0, 50_000))
    }

    #[test]
    fn keeps_whole_lines_from_the_end_and_the_date() {
        let text = log();
        let log = Log::new("end", &text);
        let date = fs::metadata(&log.0).unwrap().modified().unwrap();
        // More than one buffer is moved.
        let (before, after) = log.trim(700_000, 600_000).unwrap().expect("trimmed");
        assert_eq!(before, text.len() as u64);
        let kept = log.text();
        assert_eq!(kept.len() as u64, after);
        let rows = kept
            .strip_prefix(std::str::from_utf8(MARK).unwrap())
            .expect("marked");
        assert!(rows.len() <= 600_000 && rows.len() > 599_900);
        assert!(text.ends_with(&format!("\n{rows}")), "whole lines only");
        assert_eq!(fs::metadata(&log.0).unwrap().modified().unwrap(), date);
        // What is left is still recognised as a log.
        assert!(log.trim(500_000, 1000).unwrap().is_some());
        assert!(log.text().len() < 1100);
    }

    #[test]
    fn a_log_in_use_or_within_the_limit_is_left_alone() {
        let text = log();
        let log = Log::new("busy", &text);
        let reader = File::open(&log.0).unwrap();
        assert!(log.trim(1000, 500).unwrap().is_none(), "open for reading");
        drop(reader);
        let writer = File::options().append(true).open(&log.0).unwrap();
        assert!(log.trim(1000, 500).unwrap().is_none(), "open for writing");
        drop(writer);
        assert!(log.trim(text.len() as u64, 500).unwrap().is_none());
        log.age(Duration::ZERO);
        assert!(log.trim(1000, 500).unwrap().is_none(), "just written");
        assert_eq!(log.text(), text);
    }

    #[test]
    fn other_files_are_never_changed() {
        let text = format!("# settings\n{}", rows(0, 1000));
        let log = Log::new("other", &text);
        let error = log.trim(1000, 500).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(log.text(), text);
        let missing = Path::new("/dev/shm/vitals-trim-missing");
        assert!(trim_to(missing, 0, 0, AGE).unwrap().is_none());
        assert!(trim_to(Path::new("/dev/shm"), 0, 0, AGE).unwrap().is_none());
    }
}
