import QtQuick 2.15
import QtQuick.Controls 2.15
import QtTest 1.2
import "../qml" as App

Item {
    id: win
    width: 900
    height: 700

    QtObject {
        id: fake
        property string language: "en-US"
        property bool configStale: false
        property var rule: ({})
        property var saved: []
        property int reloads: 0
        signal ruleSaved(string error)
        signal configChanged()
        function tr(key) { return key }
        function trFmt(key, args) { return key }
        function ruleJson(id) { return JSON.stringify(rule) }
        function ruleMenuJson() { return JSON.stringify([{ id: "claude" }]) }
        function ruleWarnings(json) {
            return JSON.stringify(JSON.parse(json).listen.indexOf("0.0.0.0") === 0 ? ["public"] : [])
        }
        function saveRule(json, isNew) { saved.push({ rule: JSON.parse(json), isNew: isNew }) }
        function reloadConfig() { reloads++; configChanged() }
    }

    App.RuleEditor { id: editor; bridge: fake }

    SignalSpy { id: savedSpy; target: editor; signalName: "saved" }

    function all(item, matches, out) {
        if (matches(item))
            out.push(item)
        for (var i = 0; i < item.children.length; i++)
            all(item.children[i], matches, out)
        return out
    }

    TestCase {
        name: "Editor"
        when: windowShown

        function base(changes) {
            var rule = {
                id: "a", name: "A", enabled: true, mode: "reverse", listen: "127.0.0.1:8080",
                target: "https://api.anthropic.com", upstream: { kind: "direct" }, auth: { kind: "none" }
            }
            for (var key in changes)
                rule[key] = changes[key]
            return rule
        }

        function open(rule, id) {
            fake.rule = rule
            fake.saved = []
            fake.configStale = false
            savedSpy.clear()
            editor.load(id === undefined ? rule.id : id)
            tryCompare(editor, "opened", true)
        }

        /// 表单里第几个下拉框 / 输入框（按显示顺序）。
        function combo(n) { return all(editor.contentItem, function (i) { return i.displayText !== undefined && i.popup !== undefined }, [])[n] }
        function field(n) { return all(editor.contentItem, function (i) { return i.echoMode !== undefined && i.placeholderText !== undefined }, [])[n] }
        function button(text) { return all(editor.footer, function (i) { return i.variant !== undefined && i.text === text }, [])[0] }

        function choose(box, index) {
            box.forceActiveFocus()
            while (box.currentIndex < index) keyClick(Qt.Key_Down)
            while (box.currentIndex > index) keyClick(Qt.Key_Up)
        }

        function cleanup() {
            editor.saving = false
            editor.close()
            tryCompare(editor, "visible", false)
        }

        function test_untouched_rule_is_saved_unchanged_data() {
            return [
                { tag: "plain", rule: base({}) },
                { tag: "ipv6 and a fixed-up port", rule: base({ listen: "[::1]:0" }) },
                { tag: "uppercase scheme", rule: base({ target: "HTTPS://api.anthropic.com" }) },
                { tag: "upstream with an empty password",
                  rule: base({ upstream: { kind: "http", address: "p:1", username: "token", password: "" } }) },
                { tag: "upstream kept while unused",
                  rule: base({ upstream: { kind: "direct", address: "p:1", username: "u", password: "s" } }) },
                { tag: "token", rule: base({ auth: { kind: "token", token: "t" } }) },
                { tag: "forward with TLS, auth and an ignored target",
                  rule: base({ mode: "forward", auth: { kind: "basic", username: "u", password: "p" },
                               tls: { cert: "/c.pem", key: "/k.pem" } }) },
                { tag: "fields this form does not know",
                  rule: base({ extra: 5, upstream: { kind: "http", address: "p:1", extra: 6 } }) }
            ]
        }
        function test_untouched_rule_is_saved_unchanged(data) {
            open(data.rule)
            verify(!editor.dirty)
            editor.submit()
            compare(editor.localError, "")
            compare(fake.saved.length, 1)
            compare(fake.saved[0].rule, data.rule)
            compare(fake.saved[0].isNew, false)
        }

        function test_new_rule_gets_a_free_id() {
            open(base({ id: "", name: "" }), "")
            field(0).text = "Claude"
            editor.submit()
            compare(fake.saved[0].rule.id, "claude-2")
            compare(fake.saved[0].isNew, true)
            fake.ruleSaved("")
            tryCompare(editor, "visible", false)
            compare(savedSpy.signalArguments[0][0], "claude-2")
        }

        /// 正向模式下不该能选路径令牌；切回来时原来的选择要还在。
        function test_token_is_only_offered_in_reverse_mode() {
            open(base({ auth: { kind: "token", token: "t" } }))
            compare(combo(2).count, 3)
            choose(combo(0), 0)
            compare(combo(2).count, 2)
            compare(editor.authKind, "none")
            compare(editor.collect().target, undefined)
            choose(combo(0), 1)
            compare(editor.authKind, "token")
            verify(!editor.dirty)
        }

        function test_switching_upstream_kind_drops_nothing_typed() {
            open(base({}))
            choose(combo(1), 3)
            verify(field(3).visible)
            field(4).text = "127.0.0.1:1080"
            compare(editor.collect().upstream, { kind: "socks5", address: "127.0.0.1:1080" })
        }

        function test_warnings_follow_the_form() {
            open(base({}))
            compare(editor.warnings, [])
            field(1).text = "0.0.0.0"
            compare(editor.warnings, ["public"])
        }

        function test_failed_save_keeps_the_form() {
            open(base({}))
            field(0).text = "renamed"
            editor.submit()
            keyClick(Qt.Key_Escape)
            verify(editor.visible)
            fake.configStale = true
            fake.ruleSaved("changed elsewhere")
            compare(editor.localError, "changed elsewhere")
            compare(savedSpy.count, 0)

            mouseClick(button("gui.reload"))
            compare(fake.reloads, 1)
            compare(editor.localError, "")
            compare(field(0).text, "renamed")
            editor.submit()
            compare(fake.saved.length, 2)
        }

        function test_error_clears_once_the_form_changes() {
            open(base({}))
            field(2).text = ""
            editor.submit()
            compare(editor.localError, "gui.port_invalid")
            compare(fake.saved.length, 0)
            field(2).text = "81"
            compare(editor.localError, "")
        }

        function test_escape_works_from_the_footer() {
            open(base({}))
            button("gui.save").forceActiveFocus()
            keyClick(Qt.Key_Escape)
            tryCompare(editor, "visible", false)
        }

        function test_escape_asks_before_discarding() {
            open(base({}))
            field(0).text = "renamed"
            field(0).forceActiveFocus()
            keyClick(Qt.Key_Escape)
            wait(50)
            verify(editor.visible)
            keyClick(Qt.Key_Escape)
            wait(50)
            verify(editor.visible)
        }

        function inView(item) {
            var view = editor.contentItem
            var y = item.mapToItem(view, 0, 0).y
            return y >= 0 && y + item.height <= view.height
        }

        /// 选了上游类型，表单马上要多出几行；还没排好版，焦点就到了最下面的输入框。
        function test_focused_control_stays_in_view_when_the_form_grows() {
            open(base({}))
            wait(100)
            var fields = all(editor.contentItem, function (i) { return i.echoMode !== undefined && i.placeholderText !== undefined }, [])
            var last = fields[fields.length - 1]
            var flick = editor.contentItem.contentItem
            var before = flick.contentHeight
            choose(combo(1), 1)
            last.forceActiveFocus()
            tryVerify(function () { return flick.contentHeight > before })
            tryVerify(function () { return inView(last) })

            // 用户自己滚走之后，表单再变也不拽回来。
            flick.contentY = 0
            before = flick.contentHeight
            combo(2).currentIndex = 1 // 认证改为用户名密码，又多出几行
            tryVerify(function () { return flick.contentHeight > before })
            wait(50)
            compare(flick.contentY, 0)
            verify(!inView(last))
        }

        /// 用 Tab 一路走下去，焦点所在的控件都得看得见。
        function test_tab_keeps_the_focused_control_in_view() {
            open(base({ upstream: { kind: "http", address: "p:1" } }))
            var view = editor.contentItem
            var seen = 0
            for (var i = 0; i < 20; i++) {
                keyClick(Qt.Key_Tab)
                var item = win.Window.window.activeFocusItem
                var inForm = false
                for (var p = item; p; p = p.parent)
                    inForm = inForm || p === view
                if (!inForm)
                    continue
                seen++
                // 表单刚打开时可能还没排好版，下一帧才滚到位。
                tryVerify(function () { return inView(item) }, 2000, item + " is out of view")
            }
            verify(seen > 10)
        }
    }
}
