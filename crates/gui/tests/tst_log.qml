import QtQuick 2.15
import QtQuick.Controls 2.15
import QtTest 1.2
import "../qml" as App

Item {
    id: win
    width: 800
    height: 500

    ListModel {
        id: entries
        function plainText() { return "" }
    }

    QtObject {
        id: fake
        property string language: "en-US"
        property bool loggingEnabled: true
        function tr(key) { return key }
        function trFmt(key, args) { return key }
    }

    App.LogView {
        id: view
        anchors.fill: parent
        bridge: fake
        model: entries
    }

    function find(item, matches) {
        if (matches(item))
            return item
        for (var i = 0; i < item.children.length; i++) {
            var found = find(item.children[i], matches)
            if (found)
                return found
        }
        return null
    }

    TestCase {
        name: "Log"
        when: windowShown

        property var list: null
        property var follow: null

        function add(count) {
            for (var i = 0; i < count; i++)
                entries.append({ display_timestamp: "00:00:00", display_level: "INFO",
                                 display_level_color: "#ffffff", display_rule_id: "r",
                                 display_message: "message" })
        }

        function init() {
            entries.clear()
            list = win.find(view, function (i) { return i.positionViewAtEnd !== undefined })
            follow = win.find(view, function (i) { return i.checkState !== undefined })
            follow.checked = true
            add(200)
            // atYEnd 在排好版之前就已经是 true 了。
            tryVerify(function () { return list.contentY > 0 && list.atYEnd })
        }

        function test_follows_new_entries() {
            add(20)
            tryVerify(function () { return list.indexAt(10, list.contentY + list.height - 5) === 219 })
        }

        /// 缓冲满了之后来一条挤掉一条，行数不变，照样要跟到底。
        function test_follows_when_the_buffer_is_full() {
            for (var i = 0; i < 5; i++) {
                entries.remove(0, 20)
                add(20)
                wait(30)
            }
            tryVerify(function () { return list.indexAt(10, list.contentY + list.height - 5) === 199 })
        }

        function test_dragging_the_scrollbar_stops_following() {
            var bar = list.ScrollBar.vertical
            mousePress(bar, bar.width / 2, bar.height - 10)
            for (var y = bar.height - 10; y > bar.height / 2; y -= 10)
                mouseMove(bar, bar.width / 2, y)
            mouseRelease(bar, bar.width / 2, bar.height / 2)
            compare(follow.checked, false)
            add(1)
            wait(100)
            verify(!list.atYEnd)
        }

        function test_scrolling_up_stops_following() {
            mouseWheel(list, 100, 100, 0, 600)
            // 还在滚的时候就来了新的。
            add(1)
            tryCompare(list, "moving", false)
            compare(follow.checked, false)
            verify(!list.atYEnd)
        }
    }
}
