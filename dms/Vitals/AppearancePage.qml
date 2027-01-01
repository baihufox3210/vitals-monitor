pragma ComponentBehavior: Bound

import QtQuick
import QtQuick.Controls.Basic as Controls
import QtQuick.Layouts
import qs.Common

ColumnLayout {
    id: page
    required property var session
    required property Flickable viewport
    readonly property string look: session.draft?.style ?? "standard"
    readonly property var styles: [
        {
            id: "standard",
            label: "標準"
        },
        {
            id: "bars",
            label: "橫條"
        },
        {
            id: "strip",
            label: "單行"
        },
        {
            id: "classic",
            label: "經典"
        }
    ]
    spacing: 16

    HudControls.Section {
        title: "版面"
        HudControls.SettingRow {
            title: "風格"
            Repeater {
                model: page.styles
                delegate: HudControls.Action {
                    required property var modelData
                    implicitHeight: 30
                    text: modelData.label
                    emphasis: page.look === modelData.id ? 1 : 0
                    Accessible.name: "風格：" + text
                    onClicked: page.session.patch("style", modelData.id)
                }
            }
        }
        HudControls.SettingRow {
            title: "對齊角落"
            Repeater {
                model: ["左上", "右上", "左下", "右下"]
                delegate: HudControls.Action {
                    required property int index
                    required property string modelData
                    implicitHeight: 30
                    text: modelData
                    emphasis: page.session.draft?.corner === index ? 1 : 0
                    Accessible.name: "對齊角落：" + text
                    onClicked: page.session.patch("corner", index)
                }
            }
        }
        HudControls.SettingRow {
            title: "欄數"
            visible: page.look === "standard" || page.look === "classic"
            HudControls.NumberInput {
                session: page.session
                setting: "columns"
                from: 1
                to: 3
                Accessible.name: "欄數"
            }
        }
        HudControls.SettingRow {
            title: "寬度"
            visible: page.look !== "strip"
            HudControls.NumberInput {
                session: page.session
                setting: "width"
                from: 180
                to: 1000
                Accessible.name: "寬度"
            }
        }
        HudControls.SettingRow {
            title: "水平邊距"
            HudControls.NumberInput {
                session: page.session
                setting: "x"
                from: 0
                to: 500
                Accessible.name: "水平邊距"
            }
        }
        HudControls.SettingRow {
            title: "垂直邊距"
            HudControls.NumberInput {
                session: page.session
                setting: "y"
                from: 0
                to: 500
                Accessible.name: "垂直邊距"
            }
        }
    }

    HudControls.Section {
        title: "顯示"
        HudControls.SettingSwitch {
            session: page.session
            title: "僅在遊戲運行時顯示"
            setting: "auto_show"
        }
        HudControls.SettingSwitch {
            session: page.session
            title: "滑鼠移入時自動隱藏"
            setting: "hover_hide"
        }
    }

    ColumnLayout {
        Layout.fillWidth: true
        spacing: 6
        HudControls.Label {
            Layout.leftMargin: 2
            text: "自訂 CSS"
            muted: true
            font.pixelSize: 12 * Theme.fontScale
            font.weight: Font.DemiBold
        }
        Controls.TextArea {
            id: editor
            objectName: "cssEditor"
            Layout.fillWidth: true
            Layout.minimumHeight: 160
            Layout.bottomMargin: 3
            padding: 14
            selectionColor: Theme.primary
            selectedTextColor: Theme.primaryText
            text: page.session.draft?.css ?? ""
            color: Theme.surfaceText
            placeholderTextColor: Theme.surfaceVariantText
            placeholderText: ".hud .metric-value { color: #f1f5fa; }"
            font.family: "monospace"
            font.pixelSize: Math.max(9, Math.round(11 * Theme.fontScale))
            wrapMode: TextEdit.Wrap
            selectByMouse: true
            Accessible.name: "自訂 GTK CSS"
            background: HudControls.FieldBackground {
                focused: editor.activeFocus
            }
            onTextChanged: if (activeFocus)
                page.session.patch("css", text)
            onCursorRectangleChanged: {
                if (!activeFocus)
                    return;
                const y = mapToItem(page.viewport.contentItem, 0, cursorRectangle.y).y;
                if (y < page.viewport.contentY)
                    page.viewport.contentY = y;
                else if (y + cursorRectangle.height > page.viewport.contentY + page.viewport.height)
                    page.viewport.contentY = y + cursorRectangle.height - page.viewport.height;
            }
        }
    }
}
