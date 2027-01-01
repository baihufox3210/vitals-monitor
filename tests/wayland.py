"""Optional service smoke test on a Wayland session with layer-shell support.

Uses a private session bus with no activation, temporary configuration, a fake
systemctl and a short-lived sleep process. The preview briefly maps a real HUD.
"""

import json
import os
from pathlib import Path
import signal
import subprocess
import sys
import tempfile
import time


def wait_for(check, seconds=8):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if value := check():
            return value
        time.sleep(0.1)
    raise TimeoutError(check)


def run(binary, directory):
    def control(*args):
        result = subprocess.run(
            [binary, "--control", *args], capture_output=True, text=True, timeout=5
        )
        assert result.returncode == 0, (args, result.stderr)
        return json.loads(result.stdout) if result.stdout.strip() else None

    def finished():
        report = control("status")["recording"]
        if not report["active"] and not report["saving"]:
            return report["last"]

    def bus_call(method):
        return subprocess.run(
            ["gdbus", "call", "--session", "--dest", "org.freedesktop.DBus",
             "--object-path", "/org/freedesktop/DBus", "--method",
             f"org.freedesktop.DBus.{method}", "io.github.vitalsmonitor.Overlay"],
            capture_output=True, text=True, check=True, timeout=3,
        ).stdout.strip()

    def owned():
        return bus_call("NameHasOwner") == "(true,)"

    def ready():
        assert service.poll() is None, "HUD failed to launch"
        return owned()

    target = f"vitals-test-{os.getpid()}"
    log = directory / "timing"
    log.write_text("1 100 100 - - 0\n")
    os.utime(log, (time.time() - 10,) * 2)
    config = directory / "vitals-monitor" / "settings.json"
    config.parent.mkdir()
    config.write_text(json.dumps(dict(target=target, timing_path=str(log),
                                       overlay=False, auto_detect=False)))
    game = subprocess.Popen([target, "60"], executable="/usr/bin/sleep")
    service = subprocess.Popen([binary, "--hud"])
    try:
        wait_for(ready)
        assert control("status")["process"]["detection"] == "inactive"
        assert control("record-start")["active"]
        with log.open("a") as stream:
            for i in range(2, 22):
                stream.write(f"{i} {100 + 10*i} 10 - - 0\n")
        wait_for(lambda: control("status")["recording"]["current"]["samples"] >= 2)
        assert control("status")["process"]["pid"] == game.pid
        control("preview", '{"width":550}', "owner")
        assert control("status")["preview"]
        with log.open("a") as stream:
            stream.write("22 600 300 - - 0\n")
        time.sleep(0.45)
        control("stop-preview", "owner")
        with log.open("a") as stream:
            stream.write("23 613 13 - - 0\n")
        wait_for(lambda: control("status")["recording"]["current"]["samples"] >= 3)
        result = control("record-stop")
        assert not result["active"] and (result["saving"] or result["last"])
        summary = wait_for(finished)
        frame = summary["frame_time"]
        assert frame["raw_frames"] == 21 and frame["max_ms"] == 13, frame
        assert frame["reported_peak_ms_max"] == 13, frame
        assert json.loads(Path(summary["summary_path"]).read_text()) == summary
        assert control("record-start")["active"]
        game.terminate()
        game.wait(timeout=3)
        assert wait_for(finished)["status"] == "completed"

        game = subprocess.Popen([target, "60"], executable="/usr/bin/sleep")
        csv = Path(control("record-start")["current"]["csv_path"])
        service.terminate()
        assert service.wait(timeout=5) == 0
        assert json.loads(csv.with_suffix(".summary.json").read_text())["status"] == "completed"

        # A desktop whose systemd never reaches graphical-session.target cannot start the unit.
        (directory / "unit-fails").touch()
        control("preview", "{}", "direct")
        assert control("status")["preview"]
        pid = int(bus_call("GetConnectionUnixProcessID").strip("(),\n").split()[-1])
        os.kill(pid, signal.SIGTERM)
        wait_for(lambda: not owned())
        print("Wayland recording, preview, process exit, shutdown and direct start passed")
    finally:
        for child in (game, service):
            if child.poll() is None:
                child.terminate()
            child.wait(timeout=5)


def main():
    if len(sys.argv) == 4 and sys.argv[1] == "--private-bus":
        run(sys.argv[2], Path(sys.argv[3]))
        return
    if not os.getenv("WAYLAND_DISPLAY"):
        raise SystemExit("Run in a Wayland session with layer-shell support.")
    binary = Path(sys.argv[1] if len(sys.argv) > 1 else "target/debug/vitals-monitor").resolve(strict=True)
    with tempfile.TemporaryDirectory() as temp:
        directory = Path(temp)
        stub = directory / "systemctl"
        stub.write_text("""#!/bin/sh
case "$*" in
  "--user show --property=ActiveState --value vitals-monitor-overlay.service") echo active ;;
  "--user start vitals-monitor-overlay.service") [ ! -e "$(dirname "$0")/unit-fails" ] ;;
  *) exit 2 ;;
esac
""")
        stub.chmod(0o700)
        bus = directory / "bus.conf"
        bus.write_text("""<busconfig>
  <type>session</type>
  <listen>unix:tmpdir=/tmp</listen>
  <policy context="default">
    <allow send_destination="*" />
    <allow receive_sender="*" />
    <allow own="*" />
  </policy>
</busconfig>""")
        env = dict(os.environ, XDG_CONFIG_HOME=temp, XDG_STATE_HOME=temp,
                   XDG_CACHE_HOME=temp, PATH=temp + os.pathsep + os.environ["PATH"],
                   GDK_BACKEND="wayland", GSK_RENDERER="cairo", GTK_A11Y="none")
        subprocess.run(["dbus-run-session", f"--config-file={bus}", "--", sys.executable,
                        __file__, "--private-bus", binary, temp], env=env, check=True)


if __name__ == "__main__":
    main()
