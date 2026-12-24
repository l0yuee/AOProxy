// 日志面板。
//
// 条目由 LogModel 从环形缓冲取，写入侧已经按级别过滤过，这里不再筛。
// 等宽字体让时间戳与级别列对齐，扫读时眼睛不用左右找。
import QtQuick 2.15
import QtQuick.Controls 2.15
import QtQuick.Layouts 1.15

Item {
    id: root

    property var bridge: null
    property var model: null

    /// 点了「开启日志」。
    signal enableRequested()

    Theme { id: theme }

    function t(key) { return bridge ? (bridge.language, bridge.tr(key)) : "" }

    ColumnLayout {
        anchors.fill: parent
        spacing: 0

        Rectangle {
            Layout.fillWidth: true
            // 工具条里的按钮长到 28，36 会把它顶满。
            Layout.preferredHeight: 44
            color: theme.surface

            // 只画底边，四面描边在贴着别的面板时会显出双线。
            Rectangle {
                anchors.bottom: parent.bottom
                width: parent.width
                height: 1
                color: theme.border
            }

            RowLayout {
                anchors.fill: parent
                anchors.leftMargin: theme.pad
                anchors.rightMargin: theme.gap
                spacing: theme.gap

                Text {
                    text: root.t("gui.logs")
                    font.pixelSize: theme.fontTitle
                    font.weight: Font.Medium
                    // 这是这一屏的标题，用正文色；muted 是给次要信息的。
                    color: theme.body
                }

                Item { Layout.fillWidth: true }

                ToggleBox {
                    id: autoScroll
                    checked: true
                    text: root.t("gui.auto_scroll")
                    onToggled: if (checked) logList.positionViewAtEnd()
                }

                ActionButton {
                    text: root.t(copiedTimer.running ? "gui.copied" : "gui.copy_logs")
                    compact: true
                    enabled: logList.count > 0
                    onClicked: {
                        clipboard.text = root.model.plainText()
                        clipboard.selectAll()
                        clipboard.copy()
                        clipboard.text = ""
                        copiedTimer.restart()
                    }

                    Timer { id: copiedTimer; interval: 2000 }
                    // QML 没有直接的剪贴板接口，借一个看不见的文本框。
                    TextEdit { id: clipboard; visible: false }
                }

                ActionButton {
                    text: root.t("gui.clear_logs")
                    compact: true
                    onClicked: if (root.model) root.model.clear()
                }
            }
        }

        // 日志关着却只写「暂无日志」，会让人以为程序没在工作。
        Rectangle {
            Layout.fillWidth: true
            Layout.preferredHeight: 44
            visible: root.bridge !== null && !root.bridge.loggingEnabled
            color: theme.raised

            RowLayout {
                anchors.fill: parent
                anchors.leftMargin: theme.pad
                anchors.rightMargin: theme.gap
                spacing: theme.gap

                Text {
                    text: root.t("gui.logs_disabled")
                    color: theme.warning
                    font.pixelSize: theme.fontBody
                    elide: Text.ElideRight
                    Layout.fillWidth: true
                }

                ActionButton {
                    text: root.t("gui.logs_turn_on")
                    compact: true
                    onClicked: root.enableRequested()
                }
            }
        }

        ListView {
            id: logList
            Layout.fillWidth: true
            Layout.fillHeight: true
            model: root.model
            clip: true
            spacing: 0

            // positionViewAtEnd 要等布局算完才准，延一帧再滚。不能看 count：缓冲满了之后
            // 每次来多少条就挤掉多少条，它不再变。
            Connections {
                target: root.model
                function onRowsInserted() { if (autoScroll.checked) scrollTimer.restart() }
            }
            // 往上翻就是要看旧的，别再往下拽；翻回底部则继续跟着滚。一开始翻就得停下：
            // 日志来得密时，等翻完再停，中途就已经被拽回底部了。
            onMovementStarted: autoScroll.checked = false
            onMovementEnded: autoScroll.checked = atYEnd

            Timer {
                id: scrollTimer
                interval: 0
                // 排上之后用户可能已经往上翻了。
                onTriggered: if (autoScroll.checked) logList.positionViewAtEnd()
            }

            ScrollBar.vertical: ScrollBar {
                policy: ScrollBar.AsNeeded
                // 拖滚动条不算 movement，上面那条管不到。
                onPressedChanged: autoScroll.checked = !pressed && logList.atYEnd
            }

            Text {
                anchors.centerIn: parent
                visible: logList.count === 0
                text: root.t("gui.empty_logs")
                color: theme.muted
                font.pixelSize: theme.fontTitle
            }

            delegate: Item {
                width: logList.width
                implicitHeight: row.implicitHeight + 10

                Rectangle {
                    anchors.fill: parent
                    color: hov.hovered ? theme.raised : "transparent"
                    HoverHandler { id: hov }
                }

                RowLayout {
                    id: row
                    anchors {
                        left: parent.left; right: parent.right
                        verticalCenter: parent.verticalCenter
                        leftMargin: theme.pad; rightMargin: theme.pad
                    }
                    spacing: theme.gap

                    Text {
                        text: model.display_timestamp ?? ""
                        font.pixelSize: theme.fontSmall
                        font.family: theme.mono
                        color: theme.muted
                        // "12:34:56" 共 8 个等宽字，12px 下约 58px；留到 70 免得贴边。
                        Layout.preferredWidth: 70
                    }

                    Text {
                        // 颜色由 LogModel 的 level_color 角色给，和级别一一对应。
                        text: model.display_level ?? ""
                        color: model.display_level_color ?? theme.muted
                        font.pixelSize: theme.fontSmall
                        font.family: theme.mono
                        Layout.preferredWidth: 52
                    }

                    Text {
                        visible: (model.display_rule_id ?? "") !== ""
                        text: "[" + (model.display_rule_id ?? "") + "]"
                        font.pixelSize: theme.fontSmall
                        font.family: theme.mono
                        color: theme.accent
                    }

                    Text {
                        text: model.display_message ?? ""
                        font.pixelSize: theme.fontBody
                        color: theme.body
                        wrapMode: Text.WrapAtWordBoundaryOrAnywhere
                        Layout.fillWidth: true
                    }
                }
            }
        }
    }
}
