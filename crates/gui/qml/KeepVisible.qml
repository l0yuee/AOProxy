// 键盘焦点走到视野之外的控件上时，把它所在的滚动区跟着滚过去。各控件基元都带一个：
//
//     KeepVisible { target: root }
//
// 得到焦点的那一刻滚一次不够：排版要到下一帧才算好，刚选了上游类型就按 Tab，用的还是
// 旧的位置，随后多出来的几行会把控件挤出视野。所以焦点还在时，排版一变就再看一次。
import QtQuick 2.15

QtObject {
    id: root

    property Item target: null

    /// 控件所在的滚动区，没有焦点时为 null。
    property Flickable view: null
    /// 上次看过之后滚动区停在哪里。对不上就是用户自己滚走了，不去拽回来。
    property real settledAt: 0

    function reveal() {
        if (!view || view.contentY !== settledAt)
            return
        var margin = 12
        var top = target.mapToItem(view.contentItem, 0, 0).y - margin
        var bottom = top + target.height + margin * 2
        var end = view.originY + view.contentHeight - view.height
        if (top < view.contentY)
            view.contentY = Math.max(view.originY, top)
        else if (bottom > view.contentY + view.height)
            view.contentY = Math.max(view.originY, Math.min(end, bottom - view.height))
        settledAt = view.contentY
    }

    property Connections focusWatch: Connections {
        target: root.target
        function onActiveFocusChanged() {
            root.view = null
            // 鼠标点按钮时不滚：内容一挪，松开时指针下面已经不是它了。
            // 输入框没有 visualFocus，用鼠标点进去也滚，好看见整个框。
            if (!root.target.activeFocus || root.target.visualFocus === false)
                return
            for (var p = root.target.parent; p && !root.view; p = p.parent)
                root.view = p as Flickable
            if (!root.view)
                return
            root.settledAt = root.view.contentY
            root.reveal()
        }
    }

    // 高度变的时候各行还没挪到新位置，等这一轮排完再看。
    property Connections layoutWatch: Connections {
        target: root.view
        function onContentHeightChanged() { Qt.callLater(root.reveal) }
        function onHeightChanged() { Qt.callLater(root.reveal) }
    }
}
