// 密码输入框：平时遮住，右侧按钮可以看一眼填的对不对。
import QtQuick 2.15
import QtQuick.Layouts 1.15

RowLayout {
    id: root

    property var bridge: null
    property alias text: field.text
    signal edited()

    function t(key) { return bridge ? (bridge.language, bridge.tr(key)) : "" }

    /// 重新打开表单时恢复成遮住的。
    function hide() { reveal.shown = false }

    Theme { id: theme }

    spacing: theme.gap

    LineInput {
        id: field
        echoMode: reveal.shown ? TextInput.Normal : TextInput.Password
        onTextEdited: root.edited()
        Layout.fillWidth: true
    }

    ActionButton {
        id: reveal
        property bool shown: false
        text: root.t(shown ? "gui.hide_password" : "gui.show_password")
        onClicked: shown = !shown
    }
}
