// 单条规则卡片。
//
// 文案一律经 bridge.tr() 取，不用 qsTr：语言切换要即时生效，而 qsTr 依赖
// QTranslator，重启才会变。状态文案的键是 `state.<status>`，和模型给的
// 状态串同名，省一张映射表。
//
import QtQuick 2.15
import QtQuick.Layouts 1.15

Item {
    id: root

    property var bridge: null

    property string ruleId:   ""
    property string ruleName: ""
    property string listen:   ""
    property string detail:   ""
    property string status:   "stopped"   // stopped | starting | running | failed
    /// 规则的开关。开着却没在跑，就是没启动成。
    property bool   ruleEnabled: true
    property string trafficUp:   ""
    property string trafficDown: ""
    /// 正开着的连接数与累计连接数。
    property int    active:      0
    property int    connections: 0
    /// 启动失败的原因。
    property string reason:      ""
    property int    errors:      0
    property int    authFailures: 0
    /// 最近一次转发失败的时间与原因。
    property string lastFailure: ""
    /// 能跑、但多半不是本意的设置，一行一条。
    property string warnings:    ""

    readonly property bool live: status === "running" || status === "starting"

    /// 打开或关掉规则。对没启动成的再打开一次，就是重试。
    signal switchRequested(bool on)
    signal copyRequested()
    signal editRequested()
    signal deleteRequested()

    Theme { id: theme }

    function t(key) { return bridge ? (bridge.language, bridge.tr(key)) : "" }
    function tf(key, args) {
        return bridge ? (bridge.language, bridge.trFmt(key, JSON.stringify(args))) : ""
    }

    implicitHeight: card.implicitHeight

    // 启动与停止是同一个按钮，状态一变字就换了：连点两下的第二下会做成相反的事。
    onStatusChanged: settle.restart()
    onRuleEnabledChanged: settle.restart()
    Timer { id: settle; interval: 400 }
    readonly property bool settling: settle.running

    Rectangle {
        id: card
        anchors.left: parent.left
        anchors.right: parent.right
        implicitHeight: inner.implicitHeight + 20
        radius: theme.radius
        color: hover.hovered ? theme.raised : theme.surface
        border.width: 1
        // 停掉的规则整卡压暗，一眼能从列表里区分出来。
        border.color: root.status === "running" ? Qt.darker(theme.success, 1.8) : theme.border
        // 再暗的话卡里的小字对比度就不到 4.5:1 了。
        opacity: root.ruleEnabled || root.live ? 1.0 : 0.85

        Behavior on color { ColorAnimation { duration: 120 } }

        HoverHandler { id: hover }

        ColumnLayout {
            id: inner
            anchors {
                left: parent.left; right: parent.right; top: parent.top
                leftMargin: theme.pad; rightMargin: theme.pad; topMargin: 10
            }
            spacing: 4

            RowLayout {
                Layout.fillWidth: true
                spacing: theme.gap

                Rectangle {
                    implicitWidth: 8
                    implicitHeight: 8
                    radius: 4
                    color: theme.statusColor(root.status)
                }

                Text {
                    text: root.ruleName.length > 0 ? root.ruleName : root.ruleId
                    font.pixelSize: theme.fontTitle
                    font.weight: Font.Medium
                    color: theme.body
                    elide: Text.ElideRight
                    Layout.fillWidth: true
                }

                Text {
                    text: root.t("state." + root.status)
                    font.pixelSize: theme.fontSmall
                    color: theme.statusColor(root.status)
                }

                ActionButton {
                    objectName: "retry"
                    visible: root.status === "failed" && root.ruleEnabled
                    text: root.t("gui.retry")
                    compact: true
                    onClicked: if (!root.settling) root.switchRequested(true)
                }

                ActionButton {
                    objectName: "switch"
                    text: root.t(root.ruleEnabled ? "gui.stop" : "gui.start")
                    enabled: root.status !== "starting"
                    compact: true
                    // 英文的 "Start"/"Stop" 比中文宽，留够免得被省略号吃掉。
                    implicitWidth: 72
                    onClicked: if (!root.settling) root.switchRequested(!root.ruleEnabled)
                }
            }

            RowLayout {
                Layout.fillWidth: true
                spacing: theme.gap

                Text {
                    text: root.listen
                    font.pixelSize: theme.fontSmall
                    font.family: theme.mono
                    color: theme.accent
                }

                Text {
                    text: "·"
                    color: theme.muted
                    font.pixelSize: theme.fontSmall
                }

                Text {
                    text: root.detail
                    font.pixelSize: theme.fontSmall
                    color: theme.muted
                    elide: Text.ElideRight
                    Layout.fillWidth: true
                }
            }

            Text {
                visible: root.status === "failed" && root.reason !== ""
                text: root.reason
                font.pixelSize: theme.fontSmall
                color: theme.danger
                wrapMode: Text.WrapAtWordBoundaryOrAnywhere
                Layout.fillWidth: true
            }

            Text {
                // 停着的草稿写成什么样都不碍事。
                visible: root.warnings !== "" && (root.ruleEnabled || root.live)
                text: root.warnings
                font.pixelSize: theme.fontSmall
                color: theme.warning
                wrapMode: Text.WordWrap
                Layout.fillWidth: true
            }

            Text {
                visible: root.live && root.lastFailure !== ""
                text: root.lastFailure
                font.pixelSize: theme.fontSmall
                color: theme.danger
                wrapMode: Text.WrapAtWordBoundaryOrAnywhere
                Layout.fillWidth: true
            }

            RowLayout {
                Layout.fillWidth: true
                Layout.topMargin: 2
                spacing: theme.gap

                Text {
                    text: root.tf("gui.traffic", { up: root.trafficUp, down: root.trafficDown })
                    font.pixelSize: theme.fontSmall
                    font.family: theme.mono
                    color: theme.muted
                }

                Text {
                    text: root.tf("gui.connections", { active: root.active, total: root.connections })
                    font.pixelSize: theme.fontSmall
                    color: theme.muted
                }

                Text {
                    text: {
                        var parts = []
                        if (root.errors > 0)
                            parts.push(root.tf("gui.errors", { count: root.errors }))
                        if (root.authFailures > 0)
                            parts.push(root.tf("gui.auth_failures", { count: root.authFailures }))
                        return parts.join(" · ")
                    }
                    font.pixelSize: theme.fontSmall
                    color: theme.danger
                    elide: Text.ElideRight
                    Layout.fillWidth: true
                }

                ActionButton {
                    text: root.t("gui.copy_env")
                    compact: true
                    onClicked: root.copyRequested()
                }

                ActionButton {
                    text: root.t("gui.edit")
                    compact: true
                    onClicked: root.editRequested()
                }

                ActionButton {
                    text: root.t("gui.delete")
                    compact: true
                    labelColor: theme.danger
                    onClicked: root.deleteRequested()
                }
            }
        }
    }
}
