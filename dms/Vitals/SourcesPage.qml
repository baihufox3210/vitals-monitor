pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Layouts
import qs.Common

ColumnLayout {
    id: page
    required property var session
    readonly property var ngx: session.statusRow("NGX 日誌")
    readonly property var gnumon: session.statusRow("GNUMON")
    readonly property var frames: session.statusRow("目前影格來源")
    readonly property var problem: session.statusRow("狀態")
    readonly property var gpuChoices: {
        const current = session.draft?.gpu ?? "";
        const gpus = session.gpus;
        const out = [
            {
                id: "",
                label: "自動"
            }
        ];
        for (const gpu of gpus) {
            const name = gpu.name || gpu.id;
            const shared = gpus.filter(other => other.name === gpu.name).length > 1;
            out.push({
                id: gpu.id,
                label: shared && gpu.pci ? name + " (" + gpu.pci + ")" : name
            });
        }
        if (!out.some(option => option.id === current))
            out.push({
                id: current,
                label: (session.gpusLoaded ? "未偵測到：" : "") + current
            });
        return out;
    }
    spacing: 16

    function warningText(row) {
        return row?.level === "warn" ? row.text : "";
    }

    HudControls.Section {
        visible: page.session.draft?.gpu !== undefined
        title: "硬體"
        HudControls.Select {
            objectName: "gpuSelect"
            title: "GPU"
            options: page.gpuChoices
            value: page.session.draft?.gpu ?? ""
            onPicked: id => page.session.patch("gpu", id)
        }
        HudControls.Label {
            Layout.fillWidth: true
            Layout.bottomMargin: 10
            visible: text !== ""
            text: page.session.gpuError
            color: Theme.error
            wrapMode: Text.Wrap
        }
    }

    HudControls.Section {
        title: "影格資料"
        HudControls.SettingRow {
            title: "NGX 日誌"
            stretch: true
            hint: page.warningText(page.ngx)
            warning: true
            HudControls.Input {
                session: page.session
                setting: "timing_path"
                Accessible.name: "NGX 影格日誌"
            }
        }
        HudControls.SettingRow {
            visible: page.session.draft?.timing_log_limit_mb !== undefined
            title: "日誌上限 (MB)"
            HudControls.NumberInput {
                session: page.session
                setting: "timing_log_limit_mb"
                from: 0
                to: 10000
                stepSize: 10
                zeroText: "不限"
                Accessible.name: "日誌上限 (MB)"
            }
        }
        HudControls.SettingRow {
            title: "GNUMON CLI"
            stretch: true
            hint: page.warningText(page.gnumon)
            warning: true
            HudControls.Input {
                session: page.session
                setting: "gnumon"
                Accessible.name: "GNUMON CLI"
            }
        }
        HudControls.SettingRow {
            visible: !!page.frames || !!page.problem
            title: "目前來源"
            stretch: true
            HudControls.Label {
                Layout.fillWidth: true
                Layout.topMargin: 8
                Layout.bottomMargin: 8
                horizontalAlignment: Text.AlignRight
                text: (page.frames ?? page.problem)?.text ?? ""
                muted: true
                wrapMode: Text.Wrap
            }
        }
    }

    StatusPoll {
        session: page.session
    }
    Component.onCompleted: if (!session.gpusLoaded)
        session.loadGpus()
}
