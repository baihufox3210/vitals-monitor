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
        onTriggered: page.session.refreshStatus()
    }
}
