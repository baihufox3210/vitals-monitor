pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Layouts
import qs.Common

ColumnLayout {
    id: page
    required property var session
    readonly property var ngx: session.statusRow("ngx")
    readonly property var gnumon: session.statusRow("gnumon")
    readonly property var frames: session.statusRow("frames")
    readonly property var problem: session.statusRow("state")
    readonly property var gpuChoices: {
        const current = session.draft?.gpu ?? "";
        const gpus = session.gpus;
        const out = [
            {
                id: "",
                label: page.session.tr("自動")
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
                label: session.gpusLoaded ? page.session.tr("未偵測到：{0}", [current]) : current
            });
        return out;
    }
    spacing: 16

    function warningText(row) {
        return row?.level === "warn" ? row.text : "";
    }

    HudControls.Section {
        visible: page.session.draft?.gpu !== undefined
        title: page.session.tr("硬體")
        HudControls.Select {
            objectName: "gpuSelect"
            title: "GPU"
            collapseText: page.session.tr("收合選項")
            expandText: page.session.tr("展開選項")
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
        title: page.session.tr("影格資料")
        HudControls.SettingRow {
            title: page.session.tr("NGX 日誌")
            stretch: true
            hint: page.warningText(page.ngx)
            warning: true
            HudControls.Input {
                session: page.session
                setting: "timing_path"
                Accessible.name: page.session.tr("NGX 影格日誌")
            }
        }
        HudControls.SettingRow {
            visible: page.session.draft?.timing_log_limit_mb !== undefined
            title: page.session.tr("日誌上限 (MB)")
            HudControls.NumberInput {
                session: page.session
                setting: "timing_log_limit_mb"
                from: 0
                to: 10000
                stepSize: 10
                zeroText: page.session.tr("不限")
                Accessible.name: page.session.tr("日誌上限 (MB)")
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
            title: page.session.tr("目前來源")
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
