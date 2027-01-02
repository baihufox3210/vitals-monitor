//! Finds or starts the process that draws the HUD.
//!
//! The packaged systemd user unit is the normal way to run it, but that unit needs
//! `graphical-session.target`, which compositors started from a TTY or a plain display manager
//! entry often never reach, and some systems have no systemd at all. There the HUD is started
//! directly instead. Either way it owns [`BUS_NAME`], so the bus says whether it is running.

use crate::i18n::{tr, trf};
use gtk::{
    gio,
    glib::{self, variant::ToVariant},
};
use std::{
    fs::File,
    os::unix::process::CommandExt,
    path::PathBuf,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub const BUS_NAME: &str = "io.github.vitalsmonitor.Overlay";
pub const UNIT: &str = "vitals-monitor-overlay.service";
/// As long as the unit's own start timeout.
const START_TIMEOUT: Duration = Duration::from_secs(10);

/// Whether a HUD is running on this session bus. An error means nobody could tell.
fn owned() -> Result<bool, glib::Error> {
    gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE)?
        .call_sync(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "NameHasOwner",
            Some(&(BUS_NAME,).to_variant()),
            None,
            gio::DBusCallFlags::NONE,
            2000,
            gio::Cancellable::NONE,
        )
        .map(|reply| reply.child_value(0).get().unwrap_or(false))
}

fn systemctl(args: &[&str]) -> Result<String, String> {
    let output = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .arg(UNIT)
        .output()
        .map_err(|e| trf("無法執行 systemctl：{0}", &[&e]))?;
    if !output.status.success() {
        return Err(trf(
            "systemctl ({0})：{1}",
            &[
                &output.status,
                &String::from_utf8_lossy(&output.stderr).trim(),
            ],
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Query the actual state, rather than interpreting all nonzero `is-active` exit codes (including
/// bus failures) as a successful stop. Only a bus that answered may stand in for systemd.
pub fn running() -> Result<bool, String> {
    let bus = owned();
    if matches!(bus, Ok(true)) {
        return Ok(true);
    }
    match systemctl(&["show", "--property=ActiveState", "--value"]) {
        Ok(state) => match state.as_str() {
            "active" | "reloading" => Ok(true),
            "inactive" | "failed" => Ok(false),
            state => Err(trf("無法確認面板服務狀態（{0}），請稍後再試。", &[&state])),
        },
        Err(_) if bus.is_ok() => Ok(false),
        Err(error) => Err(error),
    }
}

/// Returns once the HUD accepts requests.
pub fn start() -> Result<(), String> {
    let bus = owned();
    if matches!(bus, Ok(true)) {
        return Ok(());
    }
    match systemctl(&["start"]) {
        Ok(_) => Ok(()),
        // Without a session bus the HUD could not be reached anyway.
        Err(error) if bus.is_err() => Err(error),
        Err(error) => spawn().map_err(|direct| format!("{direct}\n{error}")),
    }
}

/// Runs the HUD outside systemd. It outlives this process, so its output goes to a file rather
/// than to a pipe that would break.
fn spawn() -> Result<(), String> {
    let failed = |e: std::io::Error| trf("無法啟動面板：{0}", &[&e]);
    let log: PathBuf = glib::user_runtime_dir().join("vitals-monitor-hud.log");
    let output = File::create(&log).map_err(failed)?;
    let mut hud = Command::new(std::env::current_exe().map_err(failed)?)
        .arg("--hud")
        .env("GDK_BACKEND", "wayland")
        .stdin(Stdio::null())
        .stdout(output.try_clone().map_err(failed)?)
        .stderr(output)
        // Not part of the caller's terminal job, so closing that terminal leaves it running.
        .process_group(0)
        .spawn()
        .map_err(failed)?;
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if matches!(owned(), Ok(true)) {
            return Ok(());
        }
        if let Some(status) = hud.try_wait().map_err(failed)? {
            let reason = std::fs::read_to_string(&log).unwrap_or_default();
            return Err(match reason.trim() {
                "" => trf("面板啟動後隨即結束（{0}）", &[&status]),
                reason => trf("無法啟動面板：{0}", &[&reason]),
            });
        }
        if Instant::now() >= deadline {
            let _ = hud.kill();
            let _ = hud.wait();
            return Err(tr("面板啟動逾時。").into());
        }
        thread::sleep(Duration::from_millis(50));
    }
}
