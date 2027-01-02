pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Layouts
import qs.Common

ColumnLayout {
    id: page
    required property var session
    readonly property var current: session.recording
    readonly property var last: session.recordSummary
    readonly property bool stoppable: !!current || session.recordUnknown
    spacing: 16

    function clock(ms) {
        const secs = Math.floor((ms ?? 0) / 1000);
        return String(Math.floor(secs / 60)).padStart(2, "0") + ":" + String(secs % 60).padStart(2, "0");
    }

    function number(value, unit) {
        return typeof value === "number" ? value.toFixed(1) + " " + unit : "--";
    }

    function detail(report) {
        const parts = [report.game, page.session.tr("{0} 筆", [report.samples ?? 0])];
        if (report.truncated)
            parts.push(page.session.tr("已達筆數上限"));
        return parts.filter(part => !!part).join(" · ");
    }

    HudControls.Surface {
        Layout.fillWidth: true
        implicitHeight: panel.implicitHeight + 32
        RowLayout {
            id: panel
            anchors.left: parent.left
            anchors.right: parent.right
            anchors.verticalCenter: parent.verticalCenter
            anchors.leftMargin: 16
            anchors.rightMargin: 16
            spacing: 12
            ColumnLayout {
                Layout.fillWidth: true
                spacing: 4
                HudControls.Label {
                    objectName: "recordState"
                    Layout.fillWidth: true
                    text: page.session.recordUnknown ? page.session.tr("狀態未知") : page.session.recordSaving ? page.session.tr("正在儲存…") : page.current ? page.clock(page.current.elapsed_ms) : page.session.tr("未在錄製")
                    font.pixelSize: 22 * Theme.fontScale
                    font.weight: Font.DemiBold
                    elide: Text.ElideRight
                }
                HudControls.Label {
                    Layout.fillWidth: true
                    visible: text !== ""
                    readonly property string problem: page.session.recordMessage || (page.current?.error ?? "")
                    text: problem || (page.current ? page.detail(page.current) : "")
                    color: problem ? Theme.error : Theme.surfaceVariantText
                    wrapMode: Text.Wrap
                }
            }
            HudControls.Action {
                objectName: "recordButton"
                text: page.stoppable ? page.session.tr("停止") : page.session.tr("開始錄製")
                emphasis: page.stoppable ? 1 : 2
                enabled: !page.session.recordBusy && !page.session.recordSaving
                onClicked: page.session.recordCommand(page.stoppable ? "stop" : "start")
            }
        }
    }

    HudControls.Section {
        visible: !!page.last && !page.stoppable && !page.session.recordSaving
        title: page.session.tr("上次錄製")
        HudControls.SettingRow {
            title: page.clock(page.last?.duration_ms)
            hint: [page.last?.error, page.last?.summary_error].filter(text => !!text).join("\n")
            warning: true
            HudControls.Label {
                Layout.maximumWidth: page.width * 0.6
                text: page.last ? page.detail(page.last) : ""
                muted: true
                elide: Text.ElideRight
            }
        }
        Repeater {
            model: [
                {
                    title: page.session.tr("平均原生 FPS"),
                    value: page.number(page.last?.native_fps?.mean_of_samples, "FPS")
                },
                {
                    title: page.session.tr("平均輸出 FPS"),
                    value: page.number(page.last?.output_fps?.mean_of_samples, "FPS")
                },
                {
                    title: page.session.tr("影格時間 P95"),
                    value: page.number(page.last?.frame_time?.p95_ms_approx, "ms")
                }
            ]
            delegate: HudControls.SettingRow {
                required property var modelData
                title: modelData.title
                HudControls.Label {
                    text: modelData.value
                    font.weight: Font.DemiBold
                }
            }
        }
        HudControls.SettingRow {
            id: file
            readonly property string path: page.last?.csv_path ?? ""
            visible: path !== ""
            title: path.slice(path.lastIndexOf("/") + 1)
            HudControls.Action {
                text: page.session.tr("開啟資料夾")
                onClicked: Qt.openUrlExternally("file://" + encodeURI(file.path.replace(/\/[^/]*$/, "")))
            }
        }
    }

    StatusPoll {
        session: page.session
    }
}
