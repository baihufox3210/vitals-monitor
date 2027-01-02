pragma ComponentBehavior: Bound

import QtQuick
import Quickshell
import Quickshell.Io

Item {
    id: session
    visible: false
    required property bool live
    signal targetRequired
    signal profileSaved
    readonly property string executable: Quickshell.env("HOME") + "/.local/bin/vitals-monitor"
    property var draft: null
    property string operation: ""
    property bool ready: false
    property bool preview: false
    property bool dirty: false
    property bool failed: false
    property string message: ""

    // The saved choice, and what following the system means to the binary.
    property string language: ""
    property string systemLanguage: {
        const locale = Qt.locale().name;
        if (/^zh_(TW|HK|MO)/.test(locale))
            return "zh_TW";
        const short = locale.split("_")[0];
        const codes = languages.map(entry => entry.id);
        return ({zh: "zh_CN", pt: "pt_BR"})[short] ?? (codes.indexOf(short) >= 0 ? short : "en");
    }
    readonly property string shownLanguage: language || systemLanguage
    // Translations of the Traditional Chinese texts; that language needs none.
    property var table: ({})
    // The same names and order as `i18n::LANGUAGES`.
    readonly property var languages: [
        {id: "zh_TW", label: "繁體中文"},
        {id: "zh_CN", label: "简体中文"},
        {id: "en", label: "English"},
        {id: "ja", label: "日本語"},
        {id: "ko", label: "한국어"},
        {id: "es", label: "Español"},
        {id: "fr", label: "Français"},
        {id: "de", label: "Deutsch"},
        {id: "pt_BR", label: "Português (Brasil)"},
        {id: "ru", label: "Русский"},
        {id: "it", label: "Italiano"},
        {id: "pl", label: "Polski"},
        {id: "tr", label: "Türkçe"},
        {id: "vi", label: "Tiếng Việt"}
    ]

    function tr(key, args) {
        // A "context|" prefix only tells equal Chinese texts apart.
        const text = table[key] ?? key.slice(key.indexOf("|") + 1);
        return args ? text.replace(/\{(\d)\}/g, (all, i) => args[i] ?? all) : text;
    }

    onShownLanguageChanged: {
        if (shownLanguage === "zh_TW")
            table = {};
    }

    FileView {
        path: session.shownLanguage === "zh_TW" ? "" : Qt.resolvedUrl("i18n/" + session.shownLanguage + ".json").toString().replace("file://", "")
        blockLoading: true
        onLoaded: session.table = JSON.parse(text())
    }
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
    // updateMetric and moveMetric copy before editing, so this snapshot remains unchanged.
    property var savedTiles: []
    // Latest `--control status` reply while a diagnostics view is polling, else null.
    property var diagnostics: null
    property bool diagnosticsBusy: false
    property bool discardStatus: false

    // GPUs the installed binary can monitor (`--list-gpus`). A binary without that flag leaves
    // the list empty and gpusError set; the GPU row is only shown when read-config has "gpu".
    property var gpus: []
    property bool gpusLoaded: false
    property string gpuError: ""

    // Game profiles (`--profiles`). Saving snapshots the settings already applied on disk, never
    // this page's unapplied edits.
    property var profiles: []
    property bool profilesLoaded: false
    property bool profileBusy: false
    property bool profileFailed: false
    property string profileMessage: ""
    property string profileOp: ""

    // Recording (`--control record-*`). `recording` is the live status, null when idle;
    // `recordSummary` is the reply of the last stop.
    property var recording: null
    property var recordSummary: null
    property bool recordBusy: false
    property bool recordSaving: false
    property bool recordUnknown: false
    property bool recordFailed: false
    property string recordMessage: ""
    property bool recordMessageFromStatus: false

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
        if (patching && touched.tiles && capabilities.indexOf("tile_patch") >= 0)
            out.tiles = {
                base: savedTiles,
                draft: draft.tiles
            };
        if (!patching || touched.blacklist)
            out.blacklist = entries;
        return out;
    }

    function refreshStatus() {
        if (closing || diagnosticsBusy || recordBusy)
            return;
        discardStatus = false;
        diagnosticsBusy = true;
        statusRequest.command = ["/usr/bin/env", executable, "--control", "status"];
        statusRequest.running = true;
    }

    function finishStatus(code, status) {
        diagnosticsBusy = false;
        // A start/stop sent since this poll began owns the newer state, even
        // when its reply has already arrived.
        if (closing || discardStatus)
            return;
        const note = (text, level) => ({
                rows: [
                    {
                        id: "state",
                        text: text,
                        level: level
                    }
                ]
            });
        if (code !== 0 || status !== 0) {
            const problem = session.tr("無法取得診斷資料：{0}", [statusError.text.trim() || session.tr("請確認已安裝較新的 Vitals Monitor。")]);
            diagnostics = note(problem, "warn");
            acceptRecording(null, problem, true);
            return;
        }
        try {
            const data = JSON.parse(statusOutput.text);
            if (data.service === "stopped") {
                diagnostics = note(session.tr("Vitals Monitor 服務尚未啟動。按「預覽」或「套用」後會啟動並開始診斷。"), "info");
                acceptRecording({active: false}, "", true);
            } else {
                diagnostics = data;
                acceptRecording(data.recording, "", true);
            }
        } catch (error) {
            const problem = session.tr("診斷資料格式不相容，請更新 Vitals Monitor 執行檔。");
            diagnostics = note(problem, "warn");
            acceptRecording(null, problem, true);
        }
    }

    function statusRow(id) {
        return diagnostics?.rows?.find(row => row.id === id) ?? null;
    }

    function missing(code) {
        return code === 127 ? session.tr("找不到 Vitals Monitor，請確認已安裝至 {0}。", [session.executable]) : "";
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
            gpuError = missing(code) || gpuStderr.text.trim() || session.tr("無法列出 GPU，請更新 Vitals Monitor 執行檔。");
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
            gpuError = session.tr("GPU 清單格式不相容，請更新 Vitals Monitor 執行檔。");
        }
    }

    function profileCommand(op, args) {
        if (closing || profileBusy)
            return;
        profileBusy = true;
        profileOp = op;
        profileRequest.command = ["/usr/bin/env", executable, "--profiles"].concat(args);
        profileRequest.running = true;
    }

    // A refresh asked for while another command runs is done right after it, never dropped.
    property bool profileReload: false

    function loadProfiles() {
        if (profileBusy || profileRequest.running) {
            profileReload = true;
            return;
        }
        profileReload = false;
        profileCommand("list", ["list"]);
    }

    function saveProfile(name, selector) {
        profileCommand("save", ["save", name.trim(), selector.trim()]);
    }

    function removeProfile(name) {
        profileCommand("remove", ["remove", name]);
    }

    function finishProfile(code, status) {
        profileBusy = false;
        if (closing)
            return;
        const op = profileOp;
        if (code !== 0 || status !== 0) {
            profileFailed = true;
            profileMessage = missing(code) || profileError.text.trim() || session.tr("設定檔指令執行失敗，請更新 Vitals Monitor 執行檔。");
            return;
        }
        if (op === "list") {
            try {
                const data = JSON.parse(profileOutput.text);
                if (!Array.isArray(data))
                    throw new Error("format");
                profiles = data;
                profilesLoaded = true;
            } catch (error) {
                profileFailed = true;
                profileMessage = session.tr("設定檔清單格式不相容，請更新 Vitals Monitor 執行檔。");
            }
            if (profileReload)
                Qt.callLater(loadProfiles);
            return;
        }
        if (op === "save")
            profileSaved();
        profileFailed = false;
        profileMessage = profileOutput.text.trim() || (op === "save" ? session.tr("設定檔已儲存。") : session.tr("設定檔已移除。"));
        // Not restarted from inside onExited: the process has not finished tearing down yet.
        Qt.callLater(loadProfiles);
    }

    function recordCommand(op) {
        if (closing || recordBusy)
            return;
        recordBusy = true;
        if (diagnosticsBusy)
            discardStatus = true;
        recordRequest.command = ["/usr/bin/env", executable, "--control", "record-" + op];
        recordRequest.running = true;
    }

    function finishRecord(code, status) {
        recordBusy = false;
        if (closing)
            return;
        if (code !== 0 || status !== 0) {
            acceptRecording(null, missing(code) || recordError.text.trim() || session.tr("錄製指令執行失敗。"), false);
            return;
        }
        let report = null;
        try {
            report = JSON.parse(recordOutput.text);
        } catch (error) {
            // A malformed reply is an unknown state, never confirmation of a stop.
        }
        acceptRecording(report, "", false);
    }

    function acceptRecording(report, problem, poll) {
        if (!report || typeof report.active !== "boolean") {
            recordUnknown = true;
            recordSaving = false;
            recording = null;
            if (!poll || recordMessage === "" || recordMessageFromStatus) {
                recordFailed = true;
                recordMessage = problem || session.tr("錄製回覆格式不相容，請更新 Vitals Monitor 執行檔。");
                recordMessageFromStatus = poll;
            }
            return;
        }
        recordUnknown = false;
        recordSaving = !!report.saving;
        recording = report.active ? (report.current ?? {}) : null;
        recordSummary = report.last ?? null;
        if (!poll || recordMessageFromStatus) {
            recordMessage = "";
            recordFailed = false;
            recordMessageFromStatus = false;
        }
    }

    function newToken() {
        return Date.now().toString(36) + "-" + Math.floor(Math.random() * 0x7fffffff).toString(36);
    }

    function run(op) {
        if (closing || busy || (op !== "read" && !draft))
            return;
        if ((op === "apply" || op === "preview") && !draft.auto_detect && !draft.target.trim()) {
            targetRequired();
            failed = true;
            message = session.tr("請輸入遊戲執行檔名稱。");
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
            message = code === 127 ? session.tr("找不到 Vitals Monitor，請確認已安裝至 {0}。", [session.executable]) : requestError.text.trim() || session.tr("Vitals Monitor 指令執行失敗。");
            // A first preview that failed owns nothing; start the next attempt with a fresh owner.
            if (op === "preview" && !preview && token === previewToken)
                previewToken = "";
        } else if (op === "read") {
            try {
                const data = JSON.parse(requestOutput.text);
                if (!data || !Array.isArray(data.tiles) || typeof data.target !== "string" || (data.blacklist !== undefined && !Array.isArray(data.blacklist)))
                    throw new Error(session.tr("設定格式不相容，請更新 Vitals Monitor 執行檔。"));
                blacklist.clear();
                for (const entry of data.blacklist ?? [])
                    blacklist.append({
                        name: entry.name,
                        active: entry.enabled
                    });
                capabilities = Array.isArray(data.capabilities) ? data.capabilities : [];
                delete data.capabilities;
                language = data.language ?? "";
                if (data.system_language)
                    systemLanguage = data.system_language;
                delete data.system_language;
                touched = {};
                savedTiles = data.tiles;
                draft = data;
                dirty = false;
            } catch (error) {
                failed = true;
                message = session.tr("無法讀取設定：{0}", [error.message]);
            }
        } else {
            preview = op === "preview";
            // Apply ends any preview in the service; a stop ended the one this token owned.
            if (op === "apply" || (op === "stop-preview" && token === previewToken))
                previewToken = "";
            if (op === "apply") {
                // The service may have merged another editor's tile edits. A legacy
                // apply has no response body and leaves the local layout intact.
                if (touched.tiles && capabilities.indexOf("tile_patch") >= 0 && requestOutput.text.trim()) {
                    try {
                        const merged = JSON.parse(requestOutput.text).tiles;
                        if (Array.isArray(merged))
                            draft = Object.assign({}, draft, {tiles: merged});
                    } catch (error) {
                        // The apply itself succeeded. Keep using the displayed snapshot.
                    }
                }
                dirty = false;
                touched = {};
                savedTiles = draft.tiles;
                language = draft.language ?? "";
            }
            message = op === "apply" ? session.tr("設定已套用。") : op === "preview" ? session.tr("預覽中，尚未儲存。") : session.tr("預覽已關閉。");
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

    // Only a visible diagnostics view starts this (see StatusPoll); nothing runs it otherwise.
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

    Process {
        id: profileRequest
        stdout: StdioCollector {
            id: profileOutput
        }
        stderr: StdioCollector {
            id: profileError
        }
        onExited: (code, status) => session.finishProfile(code, status)
    }

    Process {
        id: recordRequest
        stdout: StdioCollector {
            id: recordOutput
        }
        stderr: StdioCollector {
            id: recordError
        }
        onExited: (code, status) => session.finishRecord(code, status)
    }
}
