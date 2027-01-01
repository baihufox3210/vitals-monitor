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
    // Shown only when the binary knows the setting.
    HudControls.SettingRow {
        visible: page.session.draft?.timing_log_limit_mb !== undefined
        controlWidth: page.railWidth * 0.58
        title: "日誌上限 (MB)"
        HudControls.NumberInput {
            session: page.session
            setting: "timing_log_limit_mb"
            from: 0
            to: 10000
            stepSize: 10
            Accessible.name: "日誌上限 (MB)，0 表示不清理"
        }
    }
    HudControls.Label {
        Layout.fillWidth: true
        Layout.topMargin: 4
        Layout.bottomMargin: 8
        visible: page.session.draft?.timing_log_limit_mb !== undefined
        muted: true
        wrapMode: Text.Wrap
        text: "0 表示不清理。設定後，日誌在遊戲結束後若超過上限（至少 10 MB），只會保留最後約 10 MB，較早的影格紀錄無法復原。"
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

    // ---- Profiles -----------------------------------------------------------------------
    HudControls.Label {
        Layout.topMargin: 18
        Layout.bottomMargin: 4
        text: "遊戲設定檔"
        font.weight: Font.DemiBold
    }
    Repeater {
        model: page.session.profiles
        delegate: RowLayout {
            id: profileLine
            required property var modelData
            Layout.fillWidth: true
            Layout.minimumHeight: 36
            spacing: 8
            ColumnLayout {
                Layout.fillWidth: true
                spacing: 0
                HudControls.Label {
                    Layout.fillWidth: true
                    text: profileLine.modelData.name
                    elide: Text.ElideRight
                }
                HudControls.Label {
                    Layout.fillWidth: true
                    muted: true
                    text: page.selectorText(profileLine.modelData)
                    elide: Text.ElideRight
                }
            }
            HudControls.Action {
                text: "覆寫"
                enabled: !page.session.profileBusy
                Accessible.name: "以此設定檔名稱覆寫：" + profileLine.modelData.name
                onClicked: {
                    profileName.text = profileLine.modelData.name;
                    profileSelector.text = page.selectorFor(profileLine.modelData);
                }
            }
            HudControls.Action {
                text: "移除"
                enabled: !page.session.profileBusy
                Accessible.name: "移除設定檔：" + profileLine.modelData.name
                onClicked: page.session.removeProfile(profileLine.modelData.name)
            }
        }
    }
    HudControls.Label {
        Layout.fillWidth: true
        visible: page.session.profilesLoaded && page.session.profiles.length === 0
        text: "尚無設定檔。"
        muted: true
    }
    HudControls.SettingRow {
        controlWidth: page.railWidth * 0.58
        title: "名稱"
        HudControls.Input {
            id: profileName
            Layout.maximumWidth: 480
            placeholderText: "設定檔名稱"
            Accessible.name: "設定檔名稱"
        }
    }
    HudControls.SettingRow {
        controlWidth: page.railWidth * 0.58
        title: "對應遊戲"
        HudControls.Input {
            id: profileSelector
            Layout.maximumWidth: 480
            placeholderText: "steam:1234 或 exe:game.exe"
            Accessible.name: "對應遊戲（steam:APPID 或 exe:名稱）"
        }
    }
    RowLayout {
        Layout.topMargin: 8
        spacing: 8
        HudControls.Action {
            text: "儲存已套用的設定"
            emphasis: 1
            enabled: !page.session.profileBusy && profileName.text.trim() !== "" && profileSelector.text.trim() !== ""
            onClicked: page.session.saveProfile(profileName.text, profileSelector.text)
        }
        HudControls.Action {
            text: "重新整理"
            enabled: !page.session.profileBusy
            onClicked: page.session.loadProfiles()
        }
    }
    HudControls.Label {
        Layout.fillWidth: true
        muted: true
        wrapMode: Text.Wrap
        text: "設定檔會儲存目前「已套用」的面板配置，" + (page.session.dirty ? "目前有尚未套用的變更，它們不會包含在內。" : "尚未套用的編輯不會包含在內。") + "同名設定檔會被覆寫。"
    }
    HudControls.Label {
        Layout.fillWidth: true
        visible: page.session.profileMessage !== ""
        text: (page.session.profileFailed ? "▲ " : "● ") + page.session.profileMessage
        wrapMode: Text.Wrap
    }

    // ---- Recording ----------------------------------------------------------------------
    HudControls.Label {
        Layout.topMargin: 18
        Layout.bottomMargin: 4
        text: "錄製"
        font.weight: Font.DemiBold
    }
    RowLayout {
        spacing: 8
        HudControls.Action {
            text: "開始錄製"
            emphasis: 1
            enabled: !page.session.recordBusy && !page.session.recording && !page.session.recordSaving
            onClicked: page.session.recordCommand("start")
        }
        HudControls.Action {
            text: "停止並產生摘要"
            enabled: !page.session.recordBusy && (!!page.session.recording || page.session.recordUnknown)
            onClicked: page.session.recordCommand("stop")
        }
    }
    HudControls.Label {
        Layout.fillWidth: true
        visible: page.session.recordSaving || page.session.recordUnknown || !!page.session.recording
        textFormat: Text.PlainText
        text: page.session.recordUnknown ? "錄製狀態未知，可重試停止錄製。" : page.session.recordSaving ? "已停止錄製，正在儲存摘要…" : "● " + page.recordingText(page.session.recording)
        wrapMode: Text.Wrap
    }
    HudControls.Label {
        Layout.fillWidth: true
        // Also the summary of a recording that ended by itself, delivered by the status poll.
        visible: !page.session.recordUnknown && !page.session.recordSaving && !page.session.recording && !!page.session.recordSummary
        textFormat: Text.PlainText
        text: page.summaryText(page.session.recordSummary)
        wrapMode: Text.Wrap
    }
    HudControls.Label {
        Layout.fillWidth: true
        visible: page.session.recordMessage !== ""
        text: (page.session.recordFailed ? "▲ " : "● ") + page.session.recordMessage
        wrapMode: Text.Wrap
    }

    function selectorFor(profile) {
        return profile.steam_app_id ? "steam:" + profile.steam_app_id : "exe:" + (profile.executable ?? "");
    }

    function selectorText(profile) {
        const parts = [];
        if (profile.steam_app_id)
            parts.push("steam:" + profile.steam_app_id);
        if (profile.executable)
            parts.push("exe:" + profile.executable);
        return parts.join(" · ");
    }

    function clock(ms) {
        const secs = Math.floor((ms ?? 0) / 1000);
        return String(Math.floor(secs / 60)).padStart(2, "0") + ":" + String(secs % 60).padStart(2, "0");
    }

    function recordingText(status) {
        if (!status)
            return "";
        let out = "錄製中 · " + clock(status.elapsed_ms) + " · " + (status.samples ?? 0) + " 筆";
        if (status.game)
            out += " · " + status.game;
        if (status.truncated)
            out += " · 已達筆數上限";
        if (status.csv_path)
            out += "\n" + status.csv_path;
        if (status.error)
            out += "\n錯誤：" + status.error;
        return out;
    }

    function summaryText(summary) {
        if (!summary)
            return "";
        const num = v => typeof v === "number" ? v.toFixed(1) : "--";
        let out = (summary.status === "completed" ? "● 上次錄製完成" : "▲ 上次錄製結束（發生錯誤，已保留部分資料）") + " · " + clock(summary.duration_ms) + " · " + (summary.samples ?? 0) + " 筆";
        if (summary.truncated)
            out += " · 已達筆數上限";
        out += "\n平均原生 " + num(summary.native_fps?.mean_of_samples) + " FPS · 平均輸出 " + num(summary.output_fps?.mean_of_samples) + " FPS · 影格時間 P95 " + num(summary.frame_time?.p95_ms_approx) + " ms";
        out += "\nCSV：" + (summary.csv_path ?? "--");
        if (summary.summary_path)
            out += "\n摘要：" + summary.summary_path;
        else if (summary.summary_error)
            out += "\n無法寫入摘要：" + summary.summary_error;
        if (summary.error)
            out += "\n錯誤：" + summary.error;
        return out;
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
            if (!page.session.profilesLoaded && !page.session.profileFailed)
                page.session.loadProfiles();
        }
    }
}
