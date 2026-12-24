import QtQuick 2.15
import QtTest 1.2
import "../qml" as App

TestCase {
    id: testCase
    name: "RuleCard"
    width: 700
    height: 200
    visible: true
    when: windowShown

    property var card: null

    QtObject {
        id: fakeBridge
        property string language: "en-US"
        function tr(key) { return key }
        function trFmt(key, args) { return key }
    }

    Component {
        id: cardComponent
        App.RuleCard { width: testCase.width; bridge: fakeBridge; ruleId: "a" }
    }

    SignalSpy { id: switched; signalName: "switchRequested" }

    function show(on, status) {
        card = createTemporaryObject(cardComponent, testCase, { ruleEnabled: on, status: status })
        verify(card !== null)
        switched.target = card
        switched.clear()
        // Clicks right after a state change are ignored on purpose.
        tryCompare(card, "settling", false)
    }

    function click(name) { mouseClick(findChild(card, name)) }

    function test_one_switch_data() {
        return [
            { tag: "off", on: false, status: "stopped", label: "gui.start", retry: false },
            { tag: "running", on: true, status: "running", label: "gui.stop", retry: false },
            { tag: "failed", on: true, status: "failed", label: "gui.stop", retry: true }
        ]
    }

    function test_one_switch(data) {
        show(data.on, data.status)
        compare(findChild(card, "switch").text, data.label)
        compare(findChild(card, "retry").visible, data.retry)
        click("switch")
        compare(switched.count, 1)
        compare(switched.signalArguments[0][0], !data.on)
    }

    // Trying again must not turn the rule off.
    function test_retry_keeps_the_rule_on() {
        show(true, "failed")
        click("retry")
        compare(switched.count, 1)
        compare(switched.signalArguments[0][0], true)
    }

    // The button changes meaning when the state does: a double click must not undo itself.
    function test_double_click_switches_once() {
        show(false, "stopped")
        click("switch")
        card.ruleEnabled = true
        card.status = "running"
        click("switch")
        compare(switched.count, 1)
    }
}
