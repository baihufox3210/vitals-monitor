pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Layouts

ColumnLayout {
    id: page
    required property var session
    readonly property bool auto: session.draft?.auto_detect ?? false
    readonly property var process: session.diagnostics?.process ?? null
    readonly property bool found: process?.detection === "found" && !!process.name
    readonly property var problem: session.statusRow("狀態")
    spacing: 16

    function selectorFor(profile) {
        return profile.steam_app_id ? "steam:" + profile.steam_app_id : "exe:" + (profile.executable ?? "");
    }

    HudControls.Section {
        title: "偵測"
        HudControls.SettingSwitch {
            session: page.session
            title: "自動偵測遊戲"
            setting: "auto_detect"
        }
        HudControls.SettingRow {
            visible: !page.auto
            title: "遊戲執行檔"
            stretch: true
            HudControls.Input {
                session: page.session
                setting: "target"
                Accessible.name: "遊戲執行檔"
            }
        }
        HudControls.SettingRow {
            title: "目前遊戲"
            hint: page.problem?.text ?? ""
            warning: page.problem?.level === "warn"
            HudControls.Label {
                objectName: "currentGame"
                Layout.maximumWidth: page.width * 0.6
                text: page.found ? page.process.name : "未偵測到"
                muted: !page.found
                elide: Text.ElideMiddle
            }
        }
    }

    HudControls.Section {
        visible: page.auto
        title: "排除的程式"
        Repeater {
            id: entries
            model: page.session.blacklist
            delegate: HudControls.SettingRow {
                id: entry
                required property int index
                required property string name
                required property bool active
                property alias field: nameField
                stretch: true
                HudControls.Input {
                    id: nameField
                    text: entry.name
                    placeholderText: "執行檔名稱"
                    Accessible.name: "執行檔名稱"
                    onTextEdited: {
                        page.session.blacklist.setProperty(entry.index, "name", text);
                        page.session.touch("blacklist");
                    }
                }
                HudControls.Switch {
                    checked: entry.active
                    Accessible.name: "排除此程式"
                    onToggled: {
                        page.session.blacklist.setProperty(entry.index, "active", checked);
                        page.session.touch("blacklist");
                    }
                }
                HudControls.Action {
                    text: "移除"
                    onClicked: {
                        page.session.touch("blacklist");
                        page.session.blacklist.remove(entry.index);
                    }
                }
            }
        }
        HudControls.SettingRow {
            title: entries.count === 0 ? "沒有排除的程式" : ""
            HudControls.Action {
                objectName: "addProgram"
                text: "新增"
                emphasis: 1
                onClicked: {
                    page.session.blacklist.append({
                        name: "",
                        active: true
                    });
                    page.session.touch("blacklist");
                    entries.itemAt(entries.count - 1)?.field.forceActiveFocus();
                }
            }
        }
    }

    HudControls.Section {
        title: "遊戲設定檔"
        Repeater {
            model: page.session.profiles
            delegate: HudControls.SettingRow {
                id: profile
                required property var modelData
                title: modelData.name
                HudControls.Label {
                    Layout.maximumWidth: page.width * 0.3
                    text: page.selectorFor(profile.modelData)
                    muted: true
                    elide: Text.ElideMiddle
                }
                HudControls.ConfirmAction {
                    title: "覆寫"
                    enabled: !page.session.profileBusy && !page.session.dirty
                    Accessible.name: "以目前設定覆寫：" + profile.modelData.name
                    onConfirmed: page.session.saveProfile(profile.modelData.name, page.selectorFor(profile.modelData))
                }
                HudControls.ConfirmAction {
                    title: "移除"
                    enabled: !page.session.profileBusy
                    Accessible.name: "移除設定檔：" + profile.modelData.name
                    onConfirmed: page.session.removeProfile(profile.modelData.name)
                }
            }
        }
        HudControls.SettingRow {
            stretch: true
            hint: page.session.profileFailed ? page.session.profileMessage : page.session.dirty ? "請先套用變更，再儲存設定檔。" : ""
            warning: page.session.profileFailed
            HudControls.Input {
                id: profileName
                Layout.preferredWidth: 1
                placeholderText: "新設定檔名稱"
                Accessible.name: "設定檔名稱"
            }
            HudControls.Input {
                id: profileSelector
                Layout.preferredWidth: 1
                placeholderText: "steam:1234 或 exe:game"
                Accessible.name: "對應遊戲（steam:APPID 或 exe:名稱）"
            }
            HudControls.Action {
                visible: page.found && profileSelector.text === ""
                text: "目前遊戲"
                onClicked: {
                    const game = page.process;
                    profileSelector.text = game.steam_app_id ? "steam:" + game.steam_app_id : "exe:" + game.name;
                    if (profileName.text === "")
                        profileName.text = game.name.replace(/\.exe$/i, "");
                }
            }
            HudControls.Action {
                text: "儲存"
                emphasis: 1
                enabled: !page.session.profileBusy && !page.session.dirty && profileName.text.trim() !== "" && profileSelector.text.trim() !== ""
                onClicked: page.session.saveProfile(profileName.text, profileSelector.text)
            }
        }
    }

    Connections {
        target: page.session
        function onProfileSaved() {
            profileName.text = "";
            profileSelector.text = "";
        }
    }
    StatusPoll {
        session: page.session
    }
    Component.onCompleted: session.loadProfiles()
}
