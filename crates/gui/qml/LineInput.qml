// 单行输入框。
//
// 名字不叫 TextInput：那是 QtQuick 的内置类型，同名文件会把它遮住。
import QtQuick 2.15
import QtQuick.Controls 2.15

TextField {
    id: root

    Theme { id: theme }

    // 表单比窗口高时，Tab 到视野之外的输入框要跟着滚过去。
    onActiveFocusChanged: {
        if (!activeFocus)
            return
        for (var p = parent; p; p = p.parent) {
            if (p.contentY === undefined || p.contentHeight === undefined)
                continue
            var y = mapToItem(p.contentItem, 0, 0).y
            var margin = 12
            if (y - margin < p.contentY)
                p.contentY = Math.max(0, y - margin)
            else if (y + height + margin > p.contentY + p.height)
                p.contentY = Math.min(p.contentHeight - p.height, y + height + margin - p.height)
            return
        }
    }

    implicitHeight: theme.controlHeight
    leftPadding: 10
    rightPadding: 10
    topPadding: 0
    bottomPadding: 0
    color: theme.body
    font.pixelSize: theme.fontBody
    placeholderTextColor: theme.muted
    selectByMouse: true
    // 选中底色用填充色那一组：亮蓝配白字只有 3.2:1，选中的那段反而看不清。
    selectionColor: theme.accentFill
    selectedTextColor: theme.onFill

    background: Rectangle {
        color: theme.raised
        radius: theme.radius
        border.width: 1
        // 聚焦时描边点亮：深色底上光标本身不够醒目。
        border.color: root.activeFocus ? theme.accent : theme.borderStrong
    }
}
