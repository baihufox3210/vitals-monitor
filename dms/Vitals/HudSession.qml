pragma ComponentBehavior: Bound

import QtQuick
import Quickshell
import Quickshell.Io

Item {
    id: session
    visible: false
    required property bool live
    signal targetRequired
    readonly property string executable: Quickshell.env("HOME") + "/.local/bin/vitals-monitor"
    property var draft: null
    property string operation: ""
    property bool ready: false
    property bool preview: false
    property bool dirty: false
    property bool failed: false
    property string message: ""
    // Opaque preview owner sent to the service. It stays the same across preview updates and is
    // replaced after a stop or apply, so a late stop from this page can never close a newer preview.
    property string previewToken: ""
    property string requestToken: ""
    property bool closing: false
    readonly property bool busy: operation !== ""
    readonly property ListModel blacklist: ListModel {}
    // What the installed binary can do, from its --read-config reply. Without "patch" every
    // request carries the complete settings, as the original protocol required.
    property var capabilities: []
    // Settings this page has edited since it last applied. With "patch", only these are sent, so
    // an apply never rewrites what another editor changed.
    property var touched: ({})
    // Latest `--control status` reply while a diagnostics view is polling, else null.
    property var diagnostics: null
    property bool diagnosticsBusy: false

    // GPUs the installed binary can monitor (`--list-gpus`). A binary without that flag leaves
    // the list empty and gpusError set; the GPU row is only shown when read-config has "gpu".
    property var gpus: []
    property bool gpusLoaded: false
    property string gpuError: ""

    function touch(key) {
        if (!touched[key])
            touched = Object.assign({}, touched, {
                [key]: true
            });
        dirty = true;
    }

    function patch(key, value) {
        if (!draft || draft[key] === value)
            return;
        draft = Object.assign({}, draft, {
            [key]: value
        });
        touch(key);
    }

    function updateMetric(index, field, checked) {
        const tiles = draft.tiles.slice();
        const tile = Object.assign({}, tiles[index]);
        if (field < 0) {
            tile.enabled = checked;
        } else {
            tile.fields = tile.fields.slice();
            tile.fields[field] = Object.assign({}, tile.fields[field], {
                enabled: checked
            });
        }
        tiles[index] = tile;
        patch("tiles", tiles);
    }

    function moveMetric(from, to) {
        const tiles = draft.tiles.slice();
        if (from < 0 || from >= tiles.length || to < 0 || to >= tiles.length || from === to)
            return;
        tiles.splice(to, 0, tiles.splice(from, 1)[0]);
        patch("tiles", tiles);
    }

    function snapshot() {
        const entries = [];
        for (let i = 0; i < blacklist.count; i++) {
            const entry = blacklist.get(i);
            entries.push({
                name: entry.name,
                enabled: entry.active
            });
        }
        const patching = capabilities.indexOf("patch") >= 0;
        const out = {};
        for (const key of Object.keys(draft)) {
            if (key !== "blacklist" && key !== "capabilities" && (!patching || touched[key]))
                out[key] = draft[key];
        }
        if (!patching || touched.blacklist)
            out.blacklist = entries;
        return out;
    }

    function refreshStatus() {
        if (closing || diagnosticsBusy)
            return;
        diagnosticsBusy = true;
        statusRequest.command = ["/usr/bin/env", executable, "--control", "status"];
        statusRequest.running = true;
    }

    function finishStatus(code, status) {
        diagnosticsBusy = false;
        if (closing)
            return;
        const note = (text, level) => ({
                rows: [
                    {
                        label: "狀態",
                        text: text,
                        level: level
                    }
                ]
            });
        if (code !== 0 || status !== 0) {
            diagnostics = note("無法取得診斷資料：" + (statusError.text.trim() || "請確認已安裝較新的 Vitals Monitor。"), "warn");
            return;
        }
        try {
            const data = JSON.parse(statusOutput.text);
            diagnostics = data.service === "stopped" ? note("Vitals Monitor 服務尚未啟動。按「預覽」或「套用」後會啟動並開始診斷。", "info") : data;
        } catch (error) {
            diagnostics = note("診斷資料格式不相容，請更新 Vitals Monitor 執行檔。", "warn");
        }
    }

    function missing(code) {
        return code === 127 ? "找不到 Vitals Monitor，請確認已安裝至 ~/.local/bin/vitals-monitor。" : "";
    }

    function loadGpus() {
        if (closing || gpuRequest.running)
            return;
        gpuRequest.command = ["/usr/bin/env", executable, "--list-gpus"];
        gpuRequest.running = true;
    }

    function finishGpus(code, status) {
        if (closing)
            return;
        gpusLoaded = true;
        if (code !== 0 || status !== 0) {
            gpus = [];
            gpuError = missing(code) || gpuStderr.text.trim() || "無法列出 GPU，請更新 Vitals Monitor 執行檔。";
            return;
        }
        try {
            const data = JSON.parse(gpuOutput.text);
            if (!Array.isArray(data))
                throw new Error("format");
            gpus = data.filter(g => g && typeof g.id === "string");
            gpuError = "";
        } catch (error) {
            gpus = [];
            gpuError = "GPU 清單格式不相容，請更新 Vitals Monitor 執行檔。";
        }
    }

    function newToken() {
        return Date.now().toString(36) + "-" + Math.floor(Math.random() * 0x7fffffff).toString(36);
    }

    function run(op) {
        if (closing || busy || (op !== "read" && !draft) || (op === "read" && draft))
            return;
        if ((op === "apply" || op === "preview") && !draft.target.trim()) {
            targetRequired();
            failed = true;
            message = "請輸入遊戲執行檔名稱。";
            return;
        }
        failed = false;
        message = "";
        operation = op;
        // env also gives us an exit code and stderr when the installed binary is missing.
        const args = ["/usr/bin/env", executable];
        if (op === "preview" && !previewToken)
            previewToken = newToken();
        requestToken = op === "preview" || op === "stop-preview" ? previewToken : "";
        if (op === "read")
            args.push("--read-config");
        else if (op === "stop-preview")
            args.push("--control", op, requestToken);
        else if (op === "preview")
            args.push("--control", op, JSON.stringify(snapshot()), requestToken);
        else
            args.push("--control", op, JSON.stringify(snapshot()));
        request.command = args;
        request.running = true;
    }

    function finish(code, status) {
        if (closing)
            return;
        const op = operation;
        const token = requestToken;
        requestToken = "";
        failed = code !== 0 || status !== 0;
        if (failed) {
            message = code === 127 ? "找不到 Vitals Monitor，請確認已安裝至 ~/.local/bin/vitals-monitor。" : requestError.text.trim() || "Vitals Monitor 指令執行失敗。";
            // A first preview that failed owns nothing; start the next attempt with a fresh owner.
            if (op === "preview" && !preview && token === previewToken)
                previewToken = "";
        } else if (op === "read") {
            try {
                const data = JSON.parse(requestOutput.text);
                if (!data || !Array.isArray(data.tiles) || typeof data.target !== "string" || (data.blacklist !== undefined && !Array.isArray(data.blacklist)))
                    throw new Error("設定格式不相容，請更新 Vitals Monitor 執行檔。");
                blacklist.clear();
                for (const entry of data.blacklist ?? [])
                    blacklist.append({
                        name: entry.name,
                        active: entry.enabled
                    });
                capabilities = Array.isArray(data.capabilities) ? data.capabilities : [];
                delete data.capabilities;
                touched = {};
                draft = data;
            } catch (error) {
                failed = true;
                message = "無法讀取設定：" + error.message;
            }
        } else {
            preview = op === "preview";
            // Apply ends any preview in the service; a stop ended the one this token owned.
            if (op === "apply" || (op === "stop-preview" && token === previewToken))
                previewToken = "";
            if (op === "apply") {
                dirty = false;
                touched = {};
            }
            message = op === "apply" ? "設定已套用。" : op === "preview" ? "預覽中，尚未儲存。" : "預覽已關閉。";
        }
        operation = "";
        if (!live && preview && op !== "stop-preview")
            Qt.callLater(() => {
                if (!session.live && session.preview)
                    session.run("stop-preview");
            });
    }

    onLiveChanged: {
        if (!ready)
            return;
        if (live && !draft && !failed)
            run("read");
        else if (!live && preview)
            run("stop-preview");
    }
    Component.onCompleted: {
        ready = true;
        if (live)
            run("read");
    }
    Component.onDestruction: {
        closing = true;
        // Dash may unload the tab while a request is in flight. This stop can reach the service
        // before that request; the token makes the service refuse the late preview, and leaves a
        // preview from a reopened page (which has a new token) alone.
        if (preview || operation === "preview")
            Quickshell.execDetached([executable, "--control", "stop-preview", previewToken]);
    }

    Process {
        id: request
        stdout: StdioCollector {
            id: requestOutput
        }
        stderr: StdioCollector {
            id: requestError
        }
        onExited: (code, status) => session.finish(code, status)
    }

    // Only a visible diagnostics view starts this (see SourcesPage); nothing runs it otherwise.
    Process {
        id: statusRequest
        stdout: StdioCollector {
            id: statusOutput
        }
        stderr: StdioCollector {
            id: statusError
        }
        onExited: (code, status) => session.finishStatus(code, status)
    }
    Process {
        id: gpuRequest
        stdout: StdioCollector {
            id: gpuOutput
        }
        stderr: StdioCollector {
            id: gpuStderr
        }
        onExited: (code, status) => session.finishGpus(code, status)
    }

}
