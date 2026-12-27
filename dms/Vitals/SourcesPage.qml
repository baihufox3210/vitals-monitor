pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Layouts

ColumnLayout {
    id: page
    required property var session
    required property real railWidth
    spacing: 0
    HudControls.SettingRow {
        controlWidth: page.railWidth * 0.58
        title: "遊戲執行檔"
        HudControls.Input {
            session: page.session
            setting: "target"
            Layout.maximumWidth: 480
            Accessible.name: "遊戲執行檔"
        }
    }
    HudControls.SettingRow {
        controlWidth: page.railWidth * 0.58
        title: "NGX 影格日誌"
        HudControls.Input {
            session: page.session
            setting: "timing_path"
            Layout.maximumWidth: 480
            Accessible.name: "NGX 影格日誌"
        }
    }
    HudControls.SettingRow {
        controlWidth: page.railWidth * 0.58
        title: "GNUMON CLI"
        HudControls.Input {
            session: page.session
            setting: "gnumon"
            Layout.maximumWidth: 480
            Accessible.name: "GNUMON CLI"
        }
    }

    // ---- GPU ----------------------------------------------------------------------------
    // Shown only when the binary reports a gpu setting. Nothing is touched until a choice is
    // clicked, so applying never rewrites a GPU the user did not change.
    readonly property bool hasGpu: page.session.draft?.gpu !== undefined
    readonly property var gpuChoices: {
        const current = page.session.draft?.gpu ?? "";
        const out = [
            {
                id: "",
                label: "自動"
            }
        ];
        let found = current === "";
        for (const gpu of page.session.gpus) {
            out.push({
                id: gpu.id,
                label: (gpu.name || gpu.id) + (gpu.pci ? " (" + gpu.pci + ")" : "")
            });
            found = found || gpu.id === current;
        }
        if (!found)
            out.push({
                id: current,
                label: "未偵測到：" + current
            });
        return out;
    }
    HudControls.Label {
        visible: page.hasGpu
        Layout.topMargin: 18
        Layout.bottomMargin: 4
        text: "GPU"
        font.weight: Font.DemiBold
    }
    Repeater {
        model: page.hasGpu ? page.gpuChoices : []
        delegate: HudControls.Action {
            required property var modelData
            Layout.fillWidth: true
            Layout.maximumWidth: 480
            pill: false
            implicitHeight: 32
            leftPadding: 10
            rightPadding: 10
            text: modelData.label
            emphasis: (page.session.draft?.gpu ?? "") === modelData.id ? 1 : 0
            enabled: !page.session.busy
            Accessible.name: "監控 GPU：" + modelData.label
            Accessible.checked: emphasis === 1
            onClicked: page.session.patch("gpu", modelData.id)
        }
    }
    HudControls.Label {
        Layout.fillWidth: true
        visible: page.hasGpu && page.session.gpuError !== ""
        text: "▲ " + page.session.gpuError
        wrapMode: Text.Wrap
    }

    HudControls.Label {
        Layout.topMargin: 18
        Layout.bottomMargin: 4
        text: "診斷"
        font.weight: Font.DemiBold
    }
    Repeater {
        model: page.session.diagnostics?.rows ?? []
        delegate: RowLayout {
            id: line
            required property var modelData
            Layout.fillWidth: true
            Layout.minimumHeight: 30
            spacing: 12
            HudControls.Label {
                Layout.alignment: Qt.AlignTop
                Layout.preferredWidth: 96
                text: line.modelData.label
                font.weight: Font.Medium
            }
            HudControls.Label {
                Layout.fillWidth: true
                Layout.alignment: Qt.AlignTop
                // Plain text with a marker, so state never depends on colour alone.
                text: (line.modelData.level === "ok" ? "● " : line.modelData.level === "warn" ? "▲ " : "") + line.modelData.text
                muted: line.modelData.level === "info"
                wrapMode: Text.Wrap
            }
        }
    }
    HudControls.Label {
        Layout.fillWidth: true
        visible: !page.session.diagnostics
        text: "正在取得診斷資料…"
        muted: true
    }
    // Polls only while this page is showing in a live Dash tab. The page is unloaded when another
    // one is selected, so nothing else ever runs this.
    Timer {
        interval: 2000
        repeat: true
        triggeredOnStart: true
        running: page.session.live && page.visible
        onTriggered: {
            page.session.refreshStatus();
            if (!page.session.gpusLoaded)
                page.session.loadGpus();
        }
    }
}
