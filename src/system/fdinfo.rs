//! Process-attributable render-engine activity from `/proc/PID/fdinfo` (drm-usage-stats).
//!
//! Intel i915/xe have no documented device-wide busy counter that unprivileged users can read, so
//! the only honest utilisation figure is "how busy did the game keep the render engine". The
//! counters are per DRM client (an open `/dev/dri/*` file), duplicated fds share a
//! `drm-client-id`, and engines are reported as busy nanoseconds (i915) or cycles (xe).
//! Everything is bounded: a cap on fd-directory entries, on fdinfo files read per sample and on
//! bytes read per file, and the fd directory is only rescanned every [`RESCAN`].

use std::{
    collections::HashMap,
    fs::{self, File},
    io::Read,
    path::Path,
    time::{Duration, Instant},
};

// Wine's esync gives a game thousands of eventfds, and a GPU opened after them has a higher number.
const MAX_FD_ENTRIES: usize = 16 * 1024;
const MAX_DRM_FDS: usize = 32;
const FDINFO_LIMIT: u64 = 16 * 1024;
const RESCAN: Duration = Duration::from_secs(10);
const MIN_INTERVAL: Duration = Duration::from_millis(200);

/// Render engine keys: `render` for i915, `rcs` for xe.
const RENDER_ENGINES: [&str; 2] = ["render", "rcs"];

#[derive(Debug, Default, PartialEq, Eq)]
pub struct FdInfo {
    pub driver: String,
    pub client: Option<u64>,
    pub pdev: Option<String>,
    pub render_ns: Option<u64>,
    pub capacity: Option<u64>,
    /// (busy cycles, total cycles) for the render engine.
    pub cycles: Option<(u64, u64)>,
}

pub fn parse(text: &str) -> FdInfo {
    let mut info = FdInfo::default();
    let (mut cycles, mut total) = (None, None);
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        let number = || value.split_ascii_whitespace().next()?.parse::<u64>().ok();
        match key.trim() {
            "drm-driver" => info.driver = value.to_owned(),
            "drm-client-id" => info.client = number(),
            "drm-pdev" => info.pdev = Some(value.to_ascii_lowercase()),
            key => {
                let Some(rest) = key.strip_prefix("drm-") else {
                    continue;
                };
                let engine_value = |prefix: &str| {
                    let engine = rest.strip_prefix(prefix)?;
                    RENDER_ENGINES.contains(&engine).then(number).flatten()
                };
                if let Some(v) = engine_value("engine-") {
                    info.render_ns = Some(info.render_ns.unwrap_or(0).saturating_add(v));
                } else if let Some(v) = engine_value("engine-capacity-") {
                    info.capacity = Some(v.max(1));
                } else if let Some(v) = engine_value("cycles-") {
                    cycles = Some(v);
                } else if let Some(v) = engine_value("total-cycles-") {
                    total = Some(v);
                }
            }
        }
    }
    info.cycles = cycles.zip(total);
    info
}

#[derive(Clone, Copy)]
struct Counter {
    ns: Option<u64>,
    capacity: u64,
    cycles: Option<(u64, u64)>,
}

pub struct RenderUsage {
    pci: String,
    nodes: Vec<String>,
    pid: Option<u32>,
    fds: Vec<u32>,
    scanned: Option<Instant>,
    stale: bool,
    prev: HashMap<u64, Counter>,
    pub(super) prev_at: Option<Instant>,
    last: Option<f64>,
    buf: String,
}

impl RenderUsage {
    pub fn new(pci: &str, nodes: &[String]) -> Self {
        Self {
            pci: pci.to_ascii_lowercase(),
            nodes: nodes.to_vec(),
            pid: None,
            fds: Vec::new(),
            scanned: None,
            stale: false,
            prev: HashMap::new(),
            prev_at: None,
            last: None,
            buf: String::new(),
        }
    }

    pub(super) fn reset(&mut self, pid: Option<u32>) {
        self.pid = pid;
        self.fds.clear();
        self.scanned = None;
        self.stale = false;
        self.prev.clear();
        self.prev_at = None;
        self.last = None;
    }

    /// Render-engine busy percentage (0–100) of `pid` on this GPU since the previous call, or
    /// `None` when the process has no readable render client or only one sample exists so far.
    pub fn sample(&mut self, proc_root: &Path, pid: u32, now: Instant) -> Option<f64> {
        if self.pid != Some(pid) {
            self.reset(Some(pid));
        }
        if let Some(at) = self.prev_at
            && now.saturating_duration_since(at) < MIN_INTERVAL
        {
            return self.last;
        }
        if self.stale || self.scanned.is_none_or(|t| now.duration_since(t) >= RESCAN) {
            self.fds = self.scan_fds(proc_root, pid);
            self.scanned = Some(now);
            self.stale = false;
        }
        let mut current = HashMap::new();
        for &fd in &self.fds {
            let path = proc_root.join(format!("{pid}/fdinfo/{fd}"));
            let Some(info) = read_limited(&path, &mut self.buf).map(|()| parse(&self.buf)) else {
                self.stale = true;
                continue;
            };
            if !matches!(info.driver.as_str(), "i915" | "xe")
                || info.pdev.as_ref().is_some_and(|p| *p != self.pci)
            {
                // A recycled fd number now pointing at something else.
                self.stale = true;
                continue;
            }
            // Without a client id duplicates cannot be detected; the fd number keeps them apart.
            let key = info.client.unwrap_or((1 << 63) | u64::from(fd));
            current.entry(key).or_insert(Counter {
                ns: info.render_ns,
                capacity: info.capacity.unwrap_or(1),
                cycles: info.cycles,
            });
        }
        let result = self.prev_at.and_then(|at| {
            let wall_ns = now.duration_since(at).as_nanos() as f64;
            let (mut pct, mut measured) = (0.0, false);
            for (id, cur) in &current {
                let Some(prev) = self.prev.get(id) else {
                    continue;
                };
                if let (Some((c1, t1)), Some((c0, t0))) = (cur.cycles, prev.cycles) {
                    if let (Some(dc), Some(dt)) = (c1.checked_sub(c0), t1.checked_sub(t0))
                        && dt > 0
                    {
                        pct += 100. * dc as f64 / dt as f64;
                        measured = true;
                    }
                } else if let (Some(n1), Some(n0)) = (cur.ns, prev.ns)
                    && let Some(dn) = n1.checked_sub(n0)
                {
                    pct += 100. * dn as f64 / (wall_ns * cur.capacity as f64);
                    measured = true;
                }
            }
            measured.then(|| pct.clamp(0., 100.))
        });
        self.prev = current;
        self.prev_at = Some(now);
        self.last = result;
        result
    }

    fn scan_fds(&self, proc_root: &Path, pid: u32) -> Vec<u32> {
        let Ok(entries) = fs::read_dir(proc_root.join(format!("{pid}/fd"))) else {
            return Vec::new();
        };
        let mut fds = Vec::new();
        for entry in entries.flatten().take(MAX_FD_ENTRIES) {
            let Some(fd) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            let Ok(target) = fs::read_link(entry.path()) else {
                continue;
            };
            let is_node = target.starts_with("/dev/dri")
                && target
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| self.nodes.iter().any(|node| node == n));
            if is_node {
                fds.push(fd);
                if fds.len() >= MAX_DRM_FDS {
                    break;
                }
            }
        }
        fds.sort_unstable();
        fds
    }
}

fn read_limited(path: &Path, buf: &mut String) -> Option<()> {
    buf.clear();
    File::open(path)
        .ok()?
        .take(FDINFO_LIMIT)
        .read_to_string(buf)
        .ok()?;
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::fixture::Tmp;

    const I915: &str = "pos:\t0\nflags:\t02100002\ndrm-driver:\ti915\ndrm-client-id:\t7\ndrm-pdev:\t0000:00:02.0\ndrm-engine-render:\t1000000 ns\ndrm-engine-capacity-render:\t1\ndrm-engine-copy:\t99 ns\ndrm-total-system0:\t4096 KiB\n";

    fn fixture(ns: u64, second_fd: bool) -> Tmp {
        let tmp = Tmp::new();
        tmp.symlink("/dev/dri/renderD128", "42/fd/5");
        if second_fd {
            // A dup of fd 5: same client id.
            tmp.symlink("/dev/dri/renderD128", "42/fd/6");
        }
        tmp.symlink("/dev/dri/renderD129", "42/fd/7");
        tmp.symlink("/dev/null", "42/fd/0");
        let body = I915.replace("1000000", &ns.to_string());
        tmp.write("42/fdinfo/5", &body);
        tmp.write("42/fdinfo/6", &body);
        tmp.write(
            "42/fdinfo/7",
            &body.replace("client-id:\t7", "client-id:\t8"),
        );
        tmp
    }

    #[test]
    fn parses_i915_and_xe_render_counters() {
        let info = parse(I915);
        assert_eq!(info.driver, "i915");
        assert_eq!(info.client, Some(7));
        assert_eq!(info.pdev.as_deref(), Some("0000:00:02.0"));
        assert_eq!(info.render_ns, Some(1_000_000));
        assert_eq!(info.capacity, Some(1));
        assert_eq!(info.cycles, None);

        let xe = parse(
            "drm-driver: xe\ndrm-client-id: 3\ndrm-cycles-rcs: 50\ndrm-total-cycles-rcs: 200\ndrm-cycles-ccs: 9\ndrm-total-cycles-ccs: 10\n",
        );
        assert_eq!(xe.cycles, Some((50, 200)));
        assert_eq!(xe.render_ns, None);
        assert_eq!(parse("garbage\n:\n").client, None);
    }

    #[test]
    fn busy_nanoseconds_become_a_percentage_and_dups_count_once() {
        let tmp = fixture(0, true);
        let nodes = ["card0".to_owned(), "renderD128".to_owned()];
        let mut usage = RenderUsage::new("0000:00:02.0", &nodes);
        let t0 = Instant::now();
        assert_eq!(
            usage.sample(tmp.path(), 42, t0),
            None,
            "first sample has no delta"
        );
        // 250 ms of render time over 1 s of wall clock, on two dup'd fds plus a foreign node.
        let body = I915.replace("1000000", "250000000");
        tmp.write("42/fdinfo/5", &body);
        tmp.write("42/fdinfo/6", &body);
        let pct = usage
            .sample(tmp.path(), 42, t0 + Duration::from_secs(1))
            .expect("measured");
        assert!((pct - 25.0).abs() < 0.01, "got {pct}");
    }

    #[test]
    fn xe_cycles_and_clamping() {
        let tmp = Tmp::new();
        tmp.symlink("/dev/dri/renderD128", "9/fd/3");
        let xe = |c: u64, t: u64| {
            format!(
                "drm-driver: xe\ndrm-client-id: 1\ndrm-cycles-rcs: {c}\ndrm-total-cycles-rcs: {t}\n"
            )
        };
        tmp.write("9/fdinfo/3", &xe(100, 1000));
        let mut usage = RenderUsage::new("0000:00:02.0", &["renderD128".to_owned()]);
        let t0 = Instant::now();
        assert_eq!(usage.sample(tmp.path(), 9, t0), None);
        tmp.write("9/fdinfo/3", &xe(600, 2000));
        let pct = usage.sample(tmp.path(), 9, t0 + Duration::from_secs(1));
        assert_eq!(pct, Some(50.0));
        tmp.write("9/fdinfo/3", &xe(9000, 2500));
        let pct = usage.sample(tmp.path(), 9, t0 + Duration::from_secs(2));
        assert_eq!(pct, Some(100.0));
    }

    #[test]
    fn unattributable_cases_stay_unavailable_not_zero() {
        let tmp = fixture(5, false);
        // Wrong GPU: the process only has render node 129 open for this selection.
        let mut other = RenderUsage::new("0000:03:00.0", &["renderD130".to_owned()]);
        let t0 = Instant::now();
        assert_eq!(other.sample(tmp.path(), 42, t0), None);
        assert_eq!(
            other.sample(tmp.path(), 42, t0 + Duration::from_secs(1)),
            None
        );
        // pdev mismatch inside fdinfo is rejected even when the node name matches.
        let mut wrong = RenderUsage::new("0000:09:00.0", &["renderD128".to_owned()]);
        assert_eq!(wrong.sample(tmp.path(), 42, t0), None);
        assert_eq!(
            wrong.sample(tmp.path(), 42, t0 + Duration::from_secs(1)),
            None
        );
        // Missing process.
        let mut gone = RenderUsage::new("0000:00:02.0", &["renderD128".to_owned()]);
        assert_eq!(gone.sample(tmp.path(), 4242, t0), None);
        // Counter that went backwards is not a measurement.
        let mut usage = RenderUsage::new("0000:00:02.0", &["renderD128".to_owned()]);
        usage.sample(tmp.path(), 42, t0);
        tmp.write("42/fdinfo/5", &I915.replace("1000000", "1"));
        assert_eq!(
            usage.sample(tmp.path(), 42, t0 + Duration::from_secs(1)),
            None
        );
    }

    #[test]
    fn fd_scan_is_bounded_and_cached() {
        let tmp = Tmp::new();
        for fd in 0..(MAX_DRM_FDS + 20) {
            tmp.symlink("/dev/dri/renderD128", &format!("1/fd/{fd}"));
        }
        let usage = RenderUsage::new("0000:00:02.0", &["renderD128".to_owned()]);
        assert_eq!(usage.scan_fds(tmp.path(), 1).len(), MAX_DRM_FDS);

        let tmp = fixture(1, false);
        let mut usage = RenderUsage::new("0000:00:02.0", &["renderD128".to_owned()]);
        let t0 = Instant::now();
        usage.sample(tmp.path(), 42, t0);
        // A new fd appears, but the cached list is kept until the rescan interval passes.
        tmp.symlink("/dev/dri/renderD128", "42/fd/9");
        usage.sample(tmp.path(), 42, t0 + Duration::from_secs(1));
        assert_eq!(usage.fds, vec![5]);
        usage.sample(tmp.path(), 42, t0 + RESCAN + Duration::from_secs(1));
        assert_eq!(usage.fds, vec![5, 9]);
    }
}
