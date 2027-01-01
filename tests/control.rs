// The actual CLI must never report success for an unconfirmed stop. Run with a
// private PATH and no session bus so these cases cannot contact the user's
// systemd or HUD.
use std::{fs, os::unix::fs::PermissionsExt, process::Command};

#[test]
fn stop_requires_confirmed_service_state() {
    let dir = std::env::temp_dir().join(format!("vitals-test-systemctl-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let query = |operation: &str, state: &str| {
        Command::new(env!("CARGO_BIN_EXE_vitals-monitor"))
            .env("PATH", &dir)
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
            .env("TEST_STATE", state)
            .args(["--control", operation])
            .output()
            .unwrap()
    };

    let missing = query("record-stop", "");
    assert!(!missing.status.success() && missing.stdout.is_empty());
    let tool = dir.join("systemctl");
    fs::write(
        &tool,
        r#"#!/bin/sh
[ "$*" = "--user show --property=ActiveState --value vitals-monitor-overlay.service" ] || exit 9
case "$TEST_STATE" in
    offline) echo "bus unavailable" >&2; exit 1 ;;
    *) echo "$TEST_STATE" ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o700)).unwrap();
    for operation in ["record-stop", "record-status", "status"] {
        for state in ["offline", "activating", "deactivating", "unknown", ""] {
            let out = query(operation, state);
            assert!(!out.status.success() && out.stdout.is_empty() && !out.stderr.is_empty());
        }
        for state in ["inactive", "failed"] {
            let out = query(operation, state);
            assert!(out.status.success());
            let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            if operation == "status" {
                assert_eq!(report["service"], "stopped");
            } else {
                assert_eq!(report["active"], false);
                assert_eq!(report["saving"], false);
            }
        }
    }
    fs::remove_file(tool).unwrap();
    fs::remove_dir(dir).unwrap();
}
