pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Layouts

ColumnLayout {
    id: page
    required property var session
    readonly property bool auto: session.draft?.auto_detect ?? false
    readonly property var process: session.diagnostics?.process ?? null
    readonly property bool found: process?.detection === "found" && !!process.name
    readonly property var problem: session.statusRow("state")
    spacing: 16

    function selectorFor(profile) {
        return profile.steam_app_id ? "steam:" + profile.steam_app_id : "exe:" + (profile.executable ?? "");
    }

    HudControls.Section {
        title: page.session.tr("偵測")
        HudControls.SettingSwitch {
            session: page.session
            title: page.session.tr("自動偵測遊戲")
            setting: "auto_detect"
        }
        HudControls.SettingRow {
            visible: !page.auto
            title: page.session.tr("遊戲執行檔")
            stretch: true
            HudControls.Input {
                session: page.session
                setting: "target"
                Accessible.name: page.session.tr("遊戲執行檔")
            }
        }
        HudControls.SettingRow {
            title: page.session.tr("目前遊戲")
            hint: page.problem?.text ?? ""
            warning: page.problem?.level === "warn"
            HudControls.Label {
                objectName: "currentGame"
                Layout.maximumWidth: page.width * 0.6
                text: page.found ? page.process.name : page.session.tr("未偵測到")
                muted: !page.found
                elide: Text.ElideMiddle
            }
        }
    }

    HudControls.Section {
        visible: page.auto
        title: page.session.tr("排除的程式")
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
                    placeholderText: page.session.tr("執行檔名稱")
                    Accessible.name: page.session.tr("執行檔名稱")
                    onTextEdited: {
                        page.session.blacklist.setProperty(entry.index, "name", text);
                        page.session.touch("blacklist");
                    }
                }
                HudControls.Switch {
                    checked: entry.active
                    Accessible.name: page.session.tr("排除此程式")
                    onToggled: {
                        page.session.blacklist.setProperty(entry.index, "active", checked);
                        page.session.touch("blacklist");
                    }
                }
                HudControls.Action {
                    text: page.session.tr("移除")
                    onClicked: {
                        page.session.touch("blacklist");
                        page.session.blacklist.remove(entry.index);
                    }
                }
            }
        }
        HudControls.SettingRow {
            title: entries.count === 0 ? page.session.tr("沒有排除的程式") : ""
            HudControls.Action {
                objectName: "addProgram"
                text: page.session.tr("新增")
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
        title: page.session.tr("遊戲設定檔")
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
                    title: page.session.tr("覆寫")
                    confirmText: page.session.tr("確定？")
                    enabled: !page.session.profileBusy && !page.session.dirty
                    Accessible.name: page.session.tr("以目前設定覆寫：{0}", [profile.modelData.name])
                    onConfirmed: page.session.saveProfile(profile.modelData.name, page.selectorFor(profile.modelData))
                }
                HudControls.ConfirmAction {
                    title: page.session.tr("移除")
                    confirmText: page.session.tr("確定？")
                    enabled: !page.session.profileBusy
                    Accessible.name: page.session.tr("移除設定檔：{0}", [profile.modelData.name])
                    onConfirmed: page.session.removeProfile(profile.modelData.name)
                }
            }
        }
        HudControls.SettingRow {
            stretch: true
            hint: page.session.profileFailed ? page.session.profileMessage : page.session.dirty ? page.session.tr("請先套用變更，再儲存設定檔。") : ""
            warning: page.session.profileFailed
            HudControls.Input {
                id: profileName
                Layout.preferredWidth: 1
                placeholderText: page.session.tr("新設定檔名稱")
                Accessible.name: page.session.tr("設定檔名稱")
            }
            HudControls.Input {
                id: profileSelector
                Layout.preferredWidth: 1
                placeholderText: page.session.tr("steam:1234 或 exe:game")
                Accessible.name: page.session.tr("對應遊戲（steam:APPID 或 exe:名稱）")
            }
            HudControls.Action {
                visible: page.found && profileSelector.text === ""
                text: page.session.tr("目前遊戲")
                onClicked: {
                    const game = page.process;
                    profileSelector.text = game.steam_app_id ? "steam:" + game.steam_app_id : "exe:" + game.name;
                    if (profileName.text === "")
                        profileName.text = game.name.replace(/\.exe$/i, "");
                }
            }
            HudControls.Action {
                text: page.session.tr("儲存")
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
