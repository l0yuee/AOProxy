// 键盘焦点走到视野之外的控件上时，把它所在的滚动区跟着滚过去。各控件基元都带一个：
//
//     KeepVisible { target: root }
import QtQuick 2.15

Connections {
    function onActiveFocusChanged() {
        // 鼠标点按钮时不滚：内容一挪，松开时指针下面已经不是它了。
        // 输入框没有 visualFocus，用鼠标点进去也滚，好看见整个框。
        if (!target.activeFocus || target.visualFocus === false)
            return
        for (var view = target.parent; view; view = view.parent) {
            if (view.contentY === undefined || view.originY === undefined)
                continue
            var margin = 12
            var top = target.mapToItem(view.contentItem, 0, 0).y - margin
            var bottom = top + target.height + margin * 2
            var end = view.originY + view.contentHeight - view.height
            if (top < view.contentY)
                view.contentY = Math.max(view.originY, top)
            else if (bottom > view.contentY + view.height)
                view.contentY = Math.max(view.originY, Math.min(end, bottom - view.height))
            return
        }
    }
}
