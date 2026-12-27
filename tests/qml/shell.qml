pragma ComponentBehavior: Bound

import QtQuick
import Quickshell

// Run with tests/qml/run.sh, which points HudSession at a private test CLI.
ShellRoot {
    HudSession {
        id: test
        live: Quickshell.env("VITALS_QML_TEST") === "1"
        property int step: 0
        onBusyChanged: Qt.callLater(advance)
        onRecordBusyChanged: Qt.callLater(advance)
        onDiagnosticsBusyChanged: Qt.callLater(advance)

        function check(condition, reason) {
            if (!condition)
                throw new Error(reason);
        }

        function advance() {
            if (!live || !ready || busy || recordBusy || diagnosticsBusy)
                return;
            try {
                if (step !== 5 && step !== 6)
                    check(!failed, message);
                check(!recordFailed, recordMessage);
                switch (step++) {
                case 0:
                    updateMetric(0, 0, false);
                    moveMetric(0, 1);
                    capabilities = ["patch"];
                    check(Array.isArray(snapshot().tiles), "legacy clients still send arrays");
                    capabilities = ["patch", "tile_patch"];
                    run("apply");
                    break;
                case 1:
                    check(!dirty && Object.keys(snapshot()).length === 0, "apply must reset the patch");
                    check(!savedTiles[0].enabled && !draft.tiles[0].enabled, "merged edit must be visible");
                    check(!savedTiles[1].fields[0].enabled, "new baseline must include local edit");
                    refreshStatus();
                    break;
                case 2:
                    check(recording?.samples === 1, "status must include the recording");
                    refreshStatus();
                    recordCommand("stop");
                    break;
                case 3:
                    check(recordSaving && !recording, "stale poll must not override stop");
                    check(diagnostics.recording.current.samples === 1, "ignore stale diagnostics");
                    refreshStatus();
                    break;
                case 4:
                    check(!recordSaving && recordSummary?.samples === 7, "poll must deliver summary");
                    acceptRecording(null, "offline", true);
                    check(recordUnknown && recordFailed, "failed poll leaves recording state unknown");
                    acceptRecording({active: false}, "", true);
                    check(!recordUnknown && !recordFailed, "a good poll must restore confirmed state");
                    moveMetric(1, 0);
                    run("apply");
                    break;
                case 5:
                    check(failed && dirty && draft.tiles[0].metric === "gpu", "conflict must keep the unsaved draft");
                    run("read");
                    break;
                case 6:
                    check(failed && dirty && draft.tiles[0].metric === "gpu", "failed reload must keep the draft");
                    run("read");
                    break;
                case 7:
                    check(!failed && !dirty && draft.tiles[0].metric === "cpu", "reload must replace the stale order");
                    check(!draft.tiles[0].enabled && Object.keys(snapshot()).length === 0, "reload must reset the patch");
                    console.log("HudSession tests passed");
                    Qt.quit();
                    break;
                }
            } catch (error) {
                console.error("HudSession failed at step", step, error);
                Qt.exit(1);
            }
        }
    }
}
