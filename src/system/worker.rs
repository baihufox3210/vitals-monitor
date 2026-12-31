//! Runs [`System`] on its own thread, so a slow sensor, driver or `/proc` read never delays the HUD
//! (drawing, hover hiding, control calls).
//!
//! One request is outstanding at a time and there is only ever one thread: if a read blocks, the
//! tiles go blank until it returns, and nothing piles up behind it.

use super::System;
use crate::config::{Config, Metric};
use std::{
    sync::{
        Arc,
        mpsc::{self, Receiver, Sender, TryRecvError},
    },
    time::{Duration, Instant},
};

pub type Values = Vec<(Metric, String)>;

/// Readings older than this no longer describe the system.
const STALL: Duration = Duration::from_secs(5);

const METRICS: [Metric; 7] = [
    Metric::Gpu,
    Metric::Vram,
    Metric::Cpu,
    Metric::Ram,
    Metric::GameProc,
    Metric::Disk,
    Metric::Network,
];

enum Job {
    Sample {
        config: Arc<Config>,
        pid: Option<u32>,
        /// Changes with the tracked process, even if its PID was recycled.
        game: u64,
    },
    Release,
}

type Handler = Box<dyn FnMut(Job) -> Option<Values> + Send>;

fn system_handler() -> Handler {
    let mut system = System::default();
    let mut current = 0;
    Box::new(move |job| match job {
        Job::Sample { config, pid, game } => {
            if std::mem::replace(&mut current, game) != game {
                system.game_changed();
            }
            system.set_gpu(config.gpu_selection());
            let mut values = Values::new();
            system.sample(&config, pid, |metric, value| values.push((metric, value)));
            Some(values)
        }
        Job::Release => {
            system.release();
            None
        }
    })
}

struct Worker {
    jobs: Sender<Job>,
    replies: Receiver<Values>,
}

impl Worker {
    fn spawn(make: fn() -> Handler) -> Option<Self> {
        let (jobs, inbox) = mpsc::channel();
        let (outbox, replies) = mpsc::channel();
        std::thread::Builder::new()
            .name("vitals-system".into())
            .spawn(move || {
                let mut handle = make();
                while let Ok(job) = inbox.recv() {
                    if let Some(values) = handle(job)
                        && outbox.send(values).is_err()
                    {
                        break;
                    }
                }
            })
            .ok()?;
        Some(Self { jobs, replies })
    }
}

struct Pending {
    sent: Instant,
    epoch: u64,
    /// The tiles were blanked because the reply is overdue.
    stalled: bool,
}

pub struct SystemClient {
    make: fn() -> Handler,
    worker: Option<Worker>,
    pending: Option<Pending>,
    config: Arc<Config>,
    /// Replies to requests from before the last change of settings, game or visibility are dropped.
    epoch: u64,
    game: u64,
}

impl SystemClient {
    pub fn new(config: &Config) -> Self {
        Self::with_handler(config, system_handler)
    }

    fn with_handler(config: &Config, make: fn() -> Handler) -> Self {
        Self {
            make,
            worker: None,
            pending: None,
            config: shared(config),
            epoch: 0,
            game: 0,
        }
    }

    pub fn configure(&mut self, config: &Config) {
        self.config = shared(config);
        self.epoch += 1;
    }

    pub fn game_changed(&mut self) {
        self.game += 1;
        self.epoch += 1;
    }

    /// Stops helpers and forgets rates. The idle thread stays: replacing one that is blocked in a
    /// read every time the HUD is toggled would pile threads up.
    pub fn release(&mut self) {
        self.epoch += 1;
        if let Some(worker) = &self.worker {
            let _ = worker.jobs.send(Job::Release);
        }
    }

    /// Asks for new readings. Returns false if the previous request is still being served.
    pub fn request(&mut self, pid: Option<u32>, now: Instant) -> bool {
        if self.pending.is_some() {
            return false;
        }
        if self.worker.is_none() {
            self.worker = Worker::spawn(self.make);
        }
        let Some(worker) = &self.worker else {
            return false;
        };
        let job = Job::Sample {
            config: Arc::clone(&self.config),
            pid,
            game: self.game,
        };
        if worker.jobs.send(job).is_err() {
            self.worker = None;
            return false;
        }
        self.pending = Some(Pending {
            sent: now,
            epoch: self.epoch,
            stalled: false,
        });
        true
    }

    /// Readings that arrived since the last call. An overdue reply blanks every tile, once.
    pub fn poll(&mut self, now: Instant) -> Option<Values> {
        let pending = self.pending.as_mut()?;
        match self.worker.as_ref()?.replies.try_recv() {
            Ok(values) => {
                let current = pending.epoch == self.epoch;
                self.pending = None;
                current.then_some(values)
            }
            Err(TryRecvError::Empty) => {
                let overdue = now.saturating_duration_since(pending.sent) > STALL;
                (overdue && !std::mem::replace(&mut pending.stalled, true)).then(blank)
            }
            Err(TryRecvError::Disconnected) => {
                // The thread died; the next request starts another.
                self.worker = None;
                self.pending = None;
                Some(blank())
            }
        }
    }
}

/// The stylesheet can be large and means nothing to the sampler.
fn shared(config: &Config) -> Arc<Config> {
    let mut config = config.clone();
    config.css = String::new();
    Arc::new(config)
}

fn blank() -> Values {
    METRICS.map(|metric| (metric, "--".into())).to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(make: fn() -> Handler) -> SystemClient {
        let config = Config::parse(br#"{"timing_path":"","css":".hud { }"}"#).unwrap();
        SystemClient::with_handler(&config, make)
    }

    fn wait(client: &mut SystemClient) -> Option<Values> {
        let start = Instant::now();
        while client.pending.is_some() && start.elapsed() < Duration::from_secs(5) {
            if let Some(values) = client.poll(start) {
                return Some(values);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        None
    }

    fn echo() -> Handler {
        Box::new(|job| match job {
            Job::Sample { pid, game, config } => {
                assert!(config.css.is_empty());
                Some(vec![(Metric::Cpu, format!("{pid:?} {game}"))])
            }
            Job::Release => None,
        })
    }

    #[test]
    fn replies_from_before_a_change_are_dropped() {
        let mut c = client(echo);
        let now = Instant::now();
        assert!(c.poll(now).is_none());
        assert!(c.request(Some(1), now));
        assert_eq!(
            wait(&mut c),
            Some(vec![(Metric::Cpu, "Some(1) 0".to_string())])
        );
        assert!(c.request(Some(1), now));
        assert!(!c.request(Some(1), now), "one request at a time");
        c.game_changed();
        assert_eq!(wait(&mut c), None, "belongs to the previous game");
        c.release();
        assert!(c.request(Some(2), now));
        assert_eq!(
            wait(&mut c),
            Some(vec![(Metric::Cpu, "Some(2) 1".to_string())])
        );
    }

    #[test]
    fn a_blocked_read_blanks_once_without_waiting_or_piling_up() {
        let mut c = client(|| {
            Box::new(|_| {
                std::thread::sleep(Duration::from_millis(400));
                Some(vec![(Metric::Cpu, "late".into())])
            })
        });
        let now = Instant::now();
        assert!(c.request(None, now));
        assert!(c.poll(now).is_none());
        let later = now + STALL + Duration::from_millis(1);
        assert_eq!(c.poll(later).map(|v| v.len()), Some(METRICS.len()));
        assert!(c.poll(later).is_none(), "blanked once");
        assert!(!c.request(None, later));
        assert!(now.elapsed() < Duration::from_millis(300), "never waited");
        assert_eq!(wait(&mut c), Some(vec![(Metric::Cpu, "late".to_string())]));
        assert!(c.request(None, later), "recovers by itself");
    }

    #[test]
    fn a_dead_worker_is_replaced() {
        let mut c = client(|| Box::new(|_| std::panic::resume_unwind(Box::new(()))));
        assert!(c.request(None, Instant::now()));
        assert_eq!(wait(&mut c), Some(blank()));
        c.make = echo;
        assert!(c.request(None, Instant::now()));
        assert!(wait(&mut c).is_some_and(|v| v.len() == 1));
    }

    #[test]
    fn samples_the_real_system() {
        let config = Config::parse(br#"{"timing_path":""}"#).unwrap();
        let mut c = SystemClient::new(&config);
        assert!(c.request(Some(std::process::id()), Instant::now()));
        let values = wait(&mut c).unwrap();
        assert_eq!(values.len(), METRICS.len());
        assert!(METRICS.iter().all(|m| values.iter().any(|(v, _)| v == m)));
    }
}
