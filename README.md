<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/wordmark-dark.svg">
    <img src="assets/wordmark-light.svg" width="480" alt="Vitals Monitor">
  </picture>
</h1>

<p align="center">
  Real-time game vitals for Wayland: a layer-shell overlay for frame pacing and hardware health,<br>
  with a settings app for any desktop and a native <a href="https://github.com/AvengeMedia/DankMaterialShell">DMS</a> dashboard.
</p>

<p align="center">
  <a href="https://github.com/baihufox3210/vitals-monitor/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/baihufox3210/vitals-monitor/actions/workflows/ci.yml/badge.svg"></a>
  <a href="https://www.rust-lang.org/"><img alt="Rust 2024" src="https://img.shields.io/badge/Rust-2024-000000?logo=rust&logoColor=white"></a>
  <a href="#requirements"><img alt="GTK 4" src="https://img.shields.io/badge/GTK-4-4A86CF?logo=gtk&logoColor=white"></a>
  <a href="#requirements"><img alt="Wayland layer-shell" src="https://img.shields.io/badge/Wayland-layer--shell-FFBC00?logo=wayland&logoColor=black"></a>
  <a href="#requirements"><img alt="DMS 2.1+" src="https://img.shields.io/badge/DMS-2.1%2B-7B61FF"></a>
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/License-MIT-green.svg"></a>
</p>

## Features

- Monitor FPS, frame time, GPU, CPU, memory, disk and network activity.
- Configure metrics, placement, games, sources and CSS in the settings app or the DMS dashboard. Both offer the same settings.
- Pick one of four HUD styles, from a full table to a single line.
- Preview changes before applying them; reorder metrics by dragging their handles.
- Use it in 繁體中文, 简体中文, English, 日本語, 한국어, Español, Français, Deutsch, Português (Brasil), Русский, Italiano, Polski, Türkçe or Tiếng Việt.

Frame metrics depend on available NGX logs or GNUMON capture data. The Games page shows the tracked process, and the Sources page shows where frame data comes from and any problem with it.

## Requirements

- Linux with a Wayland compositor that supports `wlr-layer-shell`, such as niri, Hyprland, Sway or KDE Plasma (tested on niri), or GNOME with Xwayland (see [GNOME](#gnome))
- GTK 4 (4.14 or newer) and `gtk4-layer-shell` (installed automatically as package dependencies on Arch)
- A current stable Rust toolchain and GTK 4 / `gtk4-layer-shell` development headers if building from source
- NVIDIA GPU + driver for the NVML metrics (other metrics work without it)
- DMS 2.1+ for the dashboard tab only; the settings app does not need it

## Install

### Arch Linux (x86_64)

For a signed [GitHub Release](https://github.com/baihufox3210/vitals-monitor/releases), obtain the maintainer's full primary key fingerprint through an independent trusted channel. Set `ARCH_SIGNING_FINGERPRINT` to that fingerprint before running the following commands. Older releases without a signature can be built from source using the instructions below.

```bash
(
  set -euo pipefail
  : "${ARCH_SIGNING_FINGERPRINT:?Set the trusted signing key fingerprint first}"
  [[ "$ARCH_SIGNING_FINGERPRINT" =~ ^[[:xdigit:]]{40}$ ]]
  base=https://github.com/baihufox3210/vitals-monitor/releases/latest/download
  pkg=vitals-monitor-x86_64.pkg.tar.zst
  work=$(mktemp -d)
  trap 'rm -rf -- "$work"' EXIT
  cd "$work"
  for asset in "$pkg" "$pkg.sig" vitals-monitor-signing-key.asc; do
    curl -fL -o "$asset" "$base/$asset"
  done
  gpg --homedir "$work" --batch --import vitals-monitor-signing-key.asc
  gpg --homedir "$work" --batch --export "$ARCH_SIGNING_FINGERPRINT" > trusted.gpg
  test -s trusted.gpg
  gpgv --keyring "$work/trusted.gpg" "$pkg.sig" "$pkg"
  sudo pacman -U "./$pkg"
)
```

Then enable the user service:

```bash
systemctl --user daemon-reload
systemctl --user enable vitals-monitor-overlay.service
```

Open **Vitals Monitor** from the application menu, switch on the in-game panel and choose Apply. See [Settings app](#settings-app).

If you use DMS, you can also rescan plugins and enable **Vitals Monitor** in plugin settings. The package installs the plugin to `/etc/xdg/quickshell/dms-plugins/Vitals`, a system plugin location supported by DMS 2.1.2. A Wayland graphical session is required. The Release URL becomes available after the first Release is published. The release workflow also generates a SHA-256 checksum. Depending on local pacman policy, the signing key may need to be trusted in the system package keyring.

To update, download and install the latest package again, then reload systemd and restart the service if it is running: `systemctl --user daemon-reload && systemctl --user try-restart vitals-monitor-overlay.service`. Rescan or reload the plugin in DMS. This package does not update automatically with `pacman -Syu`. Remove it with `sudo pacman -R vitals-monitor`.

If you previously installed manually, an existing `~/.config/dms/plugins/Vitals` or `~/.config/systemd/user/vitals-monitor-overlay.service` takes precedence over the packaged version. Back up and remove those copies after verifying you no longer need them; reload systemd and rescan DMS afterwards. Your settings in `~/.config/vitals-monitor/` are not removed by pacman.

To build the development version instead, clone this repository and run `makepkg -si`. The included `PKGBUILD` is not published to the AUR.

### Manual install

Install Rust and the GTK development dependencies first. For example: `sudo pacman -S gtk4 gtk4-layer-shell` on Arch, `sudo dnf install gtk4-devel gtk4-layer-shell-devel` on Fedora, or `sudo apt install libgtk-4-dev libgtk4-layer-shell-dev` on Debian 13 and newer or Ubuntu 26.04 and newer. Ubuntu 24.04 does not package `libgtk4-layer-shell-dev`: install `libgtk-4-dev`, `libwayland-dev`, `wayland-protocols`, `meson` and `ninja-build`, then build [gtk4-layer-shell](https://github.com/wmww/gtk4-layer-shell) 1.3.0 from source with `meson setup build --prefix=/usr/local --libdir=lib -Ddocs=false -Dexamples=false -Dtests=false -Dintrospection=false -Dvapi=false && sudo ninja -C build install && sudo ldconfig` (the CI workflow does the same).

```bash
git clone https://github.com/baihufox3210/vitals-monitor
cd vitals-monitor

cargo build --release
install -Dm755 target/release/vitals-monitor ~/.local/bin/vitals-monitor
install -Dm644 dms/vitals-monitor-overlay.service ~/.config/systemd/user/vitals-monitor-overlay.service

mkdir -p ~/.config/dms/plugins/Vitals
cp -r dms/Vitals/*.qml dms/Vitals/plugin.json dms/Vitals/i18n ~/.config/dms/plugins/Vitals/

systemctl --user daemon-reload
systemctl --user enable vitals-monitor-overlay.service

dms ipc call plugin-scan rescan vitalsMonitor
dms ipc call plugins enable vitalsMonitor
dms ipc call dash open plugin_vitalsMonitor
```

The last three commands and the plugin directory are only needed for DMS. To add the settings app to the application menu:

```bash
install -Dm644 assets/vitals-monitor.svg ~/.local/share/icons/hicolor/scalable/apps/vitals-monitor.svg
mkdir -p ~/.local/share/applications
sed "s|^Exec=vitals-monitor|Exec=$HOME/.local/bin/vitals-monitor|" assets/io.github.vitalsmonitor.VitalsMonitor.desktop \
  > ~/.local/share/applications/io.github.vitalsmonitor.VitalsMonitor.desktop
```

### Upgrading from FrameHUD

Settings from the old name are copied to `~/.config/vitals-monitor/settings.json` on first launch, and the original file is left untouched. Remove the old service and plugin once you are happy with the new install:

```bash
systemctl --user disable --now framehud-overlay.service
rm -f ~/.config/systemd/user/framehud-overlay.service ~/.local/bin/framehud
rm -rf ~/.config/dms/plugins/FrameHUD
systemctl --user daemon-reload
```

## Settings app

Run `vitals-monitor`, or open it from the application menu. It has the same five pages as the DMS dashboard and controls the same HUD, so you can use either or both. Closing the window ends an unsaved preview and leaves the HUD running. To turn the HUD off, switch off the in-game panel and choose Apply.

The HUD normally runs as the `vitals-monitor-overlay.service` user unit, which needs `graphical-session.target`. Some compositors never reach that target when started directly, and some systems do not use systemd. Preview and Apply then start the HUD without the unit, and its messages go to `$XDG_RUNTIME_DIR/vitals-monitor-hud.log`. To have it at login on such a desktop, add `vitals-monitor --hud` to the compositor's own startup commands, for example `exec-once = vitals-monitor --hud` in Hyprland or `exec vitals-monitor --hud` in Sway. Everywhere else, use the start-at-login switch on the Appearance page.

## GNOME

GNOME has no layer-shell, so the HUD detects this and draws itself as an Xwayland override-redirect window instead. No extension is needed. It stays above fullscreen windows, takes no focus and lets clicks through. Differences from other desktops:

- It appears on the monitor of the focused X11 window, such as a Wine or Proton game, and otherwise on the primary monitor.
- Margins are measured from the edge of the monitor, not from below the top bar.
- Hiding on hover is less reliable over native Wayland windows, because X11 cannot see the pointer there.
- With fractional scaling the text may look less sharp, depending on how GNOME scales Xwayland.

## Language

The interface follows the system locale and falls back to English. Choose another under Appearance, or set `language` in the settings file to one of `zh_TW`, `zh_CN`, `en`, `ja`, `ko`, `es`, `fr`, `de`, `pt_BR`, `ru`, `it`, `pl`, `tr` or `vi`. It applies to the HUD, the settings app and the DMS dashboard. The translations are in `dms/Vitals/i18n/`, keyed by the Traditional Chinese text; corrections are welcome.

## Configuration


Settings live in `$XDG_CONFIG_HOME/vitals-monitor/settings.json` (normally `~/.config/vitals-monitor/settings.json`). Use the settings app or the DMS dashboard to choose the target process, data sources and metrics. The default NGX log search targets Wuthering Waves; other games may require a custom source.

Choose the HUD's style on the Appearance page (`style` in the settings file):

| Style | `style` | What it shows |
| --- | --- | --- |
| Standard | `standard` | A table with the frame times below. The default |
| Bars | `bars` | Frame rate and graph on top, then a usage bar per metric |
| Strip | `strip` | One line with the essentials: loads, temperatures and memory in use, without clocks, power or frame-time percentiles. Its width follows its content |
| Classic | `classic` | The same table with the title, colours and font of 0.5 and earlier |

Metric order, metric fields and custom CSS apply to every style, and a game profile remembers its own. Bars and Strip always put the frame rate and frame times first. The number of columns applies to Standard and Classic.

The module that writes the NGX log appends to it forever, about 40 MB per hour of play. Set a log limit in Sources (`timing_log_limit_mb`, at least 10) to have the HUD service cut a larger log down to its last 10 MB or so after the game. Older entries are lost. The default of 0 never changes the file. The log is only trimmed while no program has it open, and only if it is a frame timing log.

The settings app and the DMS dashboard merge independent changes to metrics and their fields by ID. If two windows make incompatible changes to the same position, reload the settings before retrying the reorder. Settings and profiles each have a 4 MiB limit. An oversized save leaves the existing file intact.

By default the HUD hides while your pointer is over it, including in game, and once hidden it lets clicks through to the game. For games running under Xwayland, which includes Wine and Proton by default, the HUD reads the pointer position from X11 and never takes input, so this also works while a game confines the cursor to its window. Over native Wayland windows the HUD can briefly catch pointer input as the cursor enters it or during short input probes, which may affect a click, and it cannot hide while such a window confines the cursor. If you turn off hover hiding, the HUD stays visible and remains click-through at all times.

### Game detection

Automatic detection follows whichever game is running. It is on by default for new installs; change it under Games. It recognises:

- Wine and Proton games, from any launcher
- Native games launched through Steam
- Minecraft Java Edition clients from Prism Launcher, MultiMC, the official launcher and others, vanilla or modded; servers are ignored
- Native Unreal, Unity and Godot builds with their usual file names, and a list of common native games and emulators such as osu!, RetroArch, Dolphin and RPCS3

For any other game, set the target process manually. Exclude a program that is picked by mistake by its executable name. Minecraft is shown as `Minecraft` rather than `java`, which is also its name for profiles (`exe:Minecraft`).

Detection finds the process, not its frame data. FPS and frame times still need an NGX log or GNUMON capture for that game, while hardware metrics work without them.

If a clearly larger game process appears while a launcher is being tracked, the HUD switches to it within about 25 seconds, except during a recording.

### Game profiles and recordings

Save the applied HUD layout and frame sources as a game profile. Profiles match the tracked game's Steam App ID first and then its executable name. The HUD uses the global layout when there is no match. Profile data lives alongside settings in `profiles.json`.

```bash
vitals-monitor --profiles save "My Steam game" steam:1234
vitals-monitor --profiles save "My native game" exe:mygame
vitals-monitor --profiles list
```

Start or stop recording from Recording or the command line. Recording follows the selected game even with the HUD hidden, pauses during a settings preview, and finishes when the tracked process exits or changes. The CSV samples once per second and identifies measured GNUMON output FPS and estimated NGX output FPS. The JSON summary reports an approximate session P95 when the recording includes raw NGX frame times. Both files are saved under `$XDG_STATE_HOME/vitals-monitor/sessions` (normally `~/.local/state/vitals-monitor/sessions`).

```bash
vitals-monitor --control record-start
vitals-monitor --control record-stop
vitals-monitor --control record-status
```

Stopping immediately ends sampling for the session. While the CSV and JSON summary are being saved, `saving` is true and a new recording cannot start. Check `record-status` until `saving` is false, then inspect `last.status`, `last.summary_path` and any error fields. A failed service query exits nonzero. The dashboard uses the same recording data included in `--control status`.

For raw frames the HUD uses nearest-rank frame-time percentiles. The stability tile converts P50, P95 and P99 frame times to FPS using 1000 divided by milliseconds. These percentiles and the frame-time peak cover the last 10 seconds, while FPS and the average follow the last second. LOW uses P99 and is unavailable for logs containing only per-second summaries. A recording estimates the percentile over all collected raw frames with a histogram, so it may differ from the HUD's rolling window. Pre-existing and preview frames are excluded when recording starts or resumes.

### Rendering

The HUD draws on the CPU (`GSK_RENDERER=cairo`), so it holds no GPU context or video memory of its own next to the game. The compositor still blends the HUD over the game. To use another GTK renderer, set `GSK_RENDERER` in the service environment, for example with `systemctl --user edit vitals-monitor-overlay.service`.

### GPU selection

Choose a GPU in Sources. Automatic selection prefers NVIDIA, then AMD, then Intel. NVIDIA uses NVML. AMD readings come from the amdgpu driver and available hwmon sensors. Intel i915 and xe expose clocks and available hwmon readings, and the Intel utilisation number marked `proc` describes the tracked game's render activity. Available metrics depend on the driver and GPU. Run `vitals-monitor --list-gpus` to see the available device IDs.

## Development

```bash
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
```

`cargo run --release -- --sample /path/to/frame_timing.txt` reads a log without starting the overlay.

Optional integration tests from the repository root:

```bash
# Offscreen dashboard session with Quickshell and Python 3
tests/qml/run.sh

# Briefly displays a HUD on a Wayland compositor with layer-shell
cargo build --locked
python3 tests/wayland.py
```

The Wayland test uses a temporary configuration, its own D-Bus session and a systemctl stub. It checks recording boundaries, automatic stop and SIGTERM shutdown without controlling the installed service.

### Publishing an Arch package

Before tagging, configure the repository secret `ARCH_SIGNING_KEY` with an ASCII-armored private signing key, `ARCH_SIGNING_PASSPHRASE` with its passphrase, and the variable `ARCH_SIGNING_FINGERPRINT` with the 40-character primary fingerprint. Publish the fingerprint independently so users can authenticate the downloaded key. The build job has read-only repository access. The publish job signs and verifies the tested package before creating a release. Missing signing credentials or failed verification prevent publication.

## License

[MIT](LICENSE). The HUD font in `assets/fonts` is derived from [Saira](https://github.com/google/fonts/tree/main/ofl/sairasemicondensed) and licensed under the [SIL Open Font License](assets/fonts/OFL.txt).
