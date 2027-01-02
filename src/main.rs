mod config;
mod dms;
mod font;
mod frames;
mod gnumon;
mod hover;
mod i18n;
mod overlay;
mod profiles;
mod readout;
mod recording;
mod service;
mod settings;
mod status;
mod system;
mod trim;
mod xoverlay;
mod xpointer;

use gtk::{Application, prelude::*};

/// Let the GLib main loop run shutdown handlers when systemd stops the service.
fn graceful_shutdown(app: &Application) {
    for signal in [libc::SIGTERM, libc::SIGINT] {
        let weak = app.downgrade();
        glib_unix::unix_signal_add_local_once(signal, move || {
            if let Some(app) = weak.upgrade() {
                app.quit();
            }
        });
    }
}

/// Draws the HUD on the CPU unless the user chose a renderer. GTK's default would hold a GPU context
/// and video memory next to the game, for a small surface that changes a few times per second.
fn software_rendering() {
    if std::env::var_os("GSK_RENDERER").is_none() {
        // SAFETY: called from `main` before GTK or any thread starts.
        unsafe { std::env::set_var("GSK_RENDERER", "cairo") };
    }
}

fn main() {
    config::use_saved_language();
    let mut args = std::env::args_os().skip(1);
    let command = args.next();
    if command.as_deref().is_some_and(|arg| arg == "--sample") {
        let Some(path) = args.next() else {
            eprintln!("Usage: vitals-monitor --sample PATH");
            std::process::exit(2);
        };
        let mut tail = frames::FrameTail::default();
        let Some(sample) = tail.sample(std::path::Path::new(&path)) else {
            eprintln!("No recent frame data");
            std::process::exit(1);
        };
        println!(
            "Native {:.2} FPS, output {}, average {:.2} ms, peak {}",
            sample.render,
            sample
                .generated
                .map_or("--".into(), |fps| format!("~{fps:.2} FPS")),
            sample.average_ms,
            sample
                .peak_ms
                .map_or_else(|| "--".into(), |v| format!("{v:.2} ms"))
        );
        return;
    }

    match command.and_then(|arg| arg.into_string().ok()).as_deref() {
        Some("--read-config") => std::process::exit(dms::read_config()),
        Some("--nvml") => std::process::exit(system::nvml_worker()),
        Some("--list-gpus") => match serde_json::to_string(&system::gpu_devices()) {
            Ok(json) => {
                println!("{json}");
                return;
            }
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        },
        Some("--profiles") => std::process::exit(profiles::run(args)),
        Some("--hud") => {
            software_rendering();
            xoverlay::choose_backend();
            font::load();
            std::process::exit(dms::run(&["vitals-monitor".into(), "serve".into()]))
        }
        Some("--control") => {
            let mut command = vec!["vitals-monitor".into(), "control".into()];
            command.extend(args.map(|arg| arg.to_string_lossy().into_owned()));
            std::process::exit(dms::control(&command));
        }
        _ => (),
    }

    let app = Application::new(
        Some("io.github.vitalsmonitor.VitalsMonitor"),
        Default::default(),
    );
    app.connect_startup(graceful_shutdown);
    app.connect_activate(|app| {
        if let Some(window) = app
            .windows()
            .into_iter()
            .find(|w| w.widget_name() == "vitals-monitor-settings")
        {
            window.present();
            return;
        }
        settings::open(app);
    });
    app.run();
}
