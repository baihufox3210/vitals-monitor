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
            label: page.session.tr("標準")
        },
        {
            id: "bars",
            label: page.session.tr("橫條")
        },
        {
            id: "strip",
            label: page.session.tr("單行")
        },
        {
            id: "classic",
            label: page.session.tr("經典")
        }
    ]
    spacing: 16

    HudControls.Section {
        title: page.session.tr("版面")
        HudControls.SettingRow {
            title: page.session.tr("風格")
            Repeater {
                model: page.styles
                delegate: HudControls.Action {
                    required property var modelData
                    implicitHeight: 30
                    text: modelData.label
                    emphasis: page.look === modelData.id ? 1 : 0
                    Accessible.name: page.session.tr("風格：{0}", [text])
                    onClicked: page.session.patch("style", modelData.id)
                }
            }
        }
        HudControls.SettingRow {
            title: page.session.tr("對齊角落")
            Repeater {
                model: [page.session.tr("左上"), page.session.tr("右上"), page.session.tr("左下"), page.session.tr("右下")]
                delegate: HudControls.Action {
                    required property int index
                    required property string modelData
                    implicitHeight: 30
                    text: modelData
                    emphasis: page.session.draft?.corner === index ? 1 : 0
                    Accessible.name: page.session.tr("對齊角落：{0}", [text])
                    onClicked: page.session.patch("corner", index)
                }
            }
        }
        HudControls.SettingRow {
            title: page.session.tr("欄數")
            visible: page.look === "standard" || page.look === "classic"
            HudControls.NumberInput {
                session: page.session
                setting: "columns"
                from: 1
                to: 3
                Accessible.name: page.session.tr("欄數")
            }
        }
        HudControls.SettingRow {
            title: page.session.tr("寬度")
            visible: page.look !== "strip"
            HudControls.NumberInput {
                session: page.session
                setting: "width"
                from: 180
                to: 1000
                Accessible.name: page.session.tr("寬度")
            }
        }
        HudControls.SettingRow {
            title: page.session.tr("水平邊距")
            HudControls.NumberInput {
                session: page.session
                setting: "x"
                from: 0
                to: 500
                Accessible.name: page.session.tr("水平邊距")
            }
        }
        HudControls.SettingRow {
            title: page.session.tr("垂直邊距")
            HudControls.NumberInput {
                session: page.session
                setting: "y"
                from: 0
                to: 500
                Accessible.name: page.session.tr("垂直邊距")
            }
        }
    }

    HudControls.Section {
        title: page.session.tr("顯示")
        HudControls.SettingSwitch {
            session: page.session
            title: page.session.tr("僅在遊戲運行時顯示")
            setting: "auto_show"
        }
        HudControls.SettingSwitch {
            session: page.session
            title: page.session.tr("滑鼠移入時自動隱藏")
            setting: "hover_hide"
        }
        HudControls.Select {
            objectName: "languageSelect"
            title: page.session.tr("介面語言")
            collapseText: page.session.tr("收合選項")
            expandText: page.session.tr("展開選項")
            options: [{id: "", label: page.session.tr("跟隨系統")}].concat(page.session.languages)
            value: page.session.draft?.language ?? ""
            onPicked: id => page.session.patch("language", id)
        }
    }

    ColumnLayout {
        Layout.fillWidth: true
        spacing: 6
        HudControls.Label {
            Layout.leftMargin: 2
            text: page.session.tr("自訂 CSS")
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
            Accessible.name: page.session.tr("自訂 GTK CSS")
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
