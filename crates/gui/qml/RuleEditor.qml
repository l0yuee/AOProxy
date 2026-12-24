// 规则编辑对话框。新建与修改是同一条路径：`ruleJson("")` 给模板，
// `ruleJson(id)` 给现有规则，表单只负责把 JSON 铺进控件、再把控件里的值写回去。
//
// 字段可见性跟着模式与认证方式走：正向模式没有目标地址，路径令牌只在反向
// 模式下成立。入站 TLS 两种模式都有：正向模式配上 TLS 就是 HTTPS 代理，
// 公网网关正是这么用的（见 README 的服务器示例）。
//
// 校验归核心管，保存时做，结论经 ruleSaved 回来，对话框此时还开着。界面自己只查
// 拆成几个输入框之后核心说不清楚的那几项（端口没填、证书只给了一半）。
import QtQuick 2.15
import QtQuick.Controls 2.15
import QtQuick.Layouts 1.15

Dialog {
    id: root

    property var bridge: null
    /// 空串表示新建。非空时 ID 不可改，免得改完变成新增一条、旧的还留着。
    /// 新建时 ID 不得与已有规则重复，否则按 ID 覆盖会把那条规则悄悄换掉。
    property string editingId: ""
    /// 没存下的原因，显示在页脚。表单一改就清掉：它说的已经是上一版了。
    property string localError: ""

    /// 打开时读到的规则。保存时在它上面改，表单上没有的字段才不会丢。
    property var loaded: ({})
    /// 表单里的全部内容，与打开时的 original 比就知道有没有改动。
    readonly property string current: snapshot()
    property string original: ""
    readonly property bool dirty: current !== original
    onCurrentChanged: localError = ""

    /// 已交给引擎保存，等 ruleSaved 回话。期间不让再点。
    property bool saving: false

    /// 存下了。主窗口据此把列表滚到这条规则。
    signal saved(string id)

    Theme { id: theme }

    // tr() 是函数，绑定不会因语言切换自动失效；先读一次 language 建立依赖。
    function t(key) { return bridge ? (bridge.language, bridge.tr(key)) : "" }

    readonly property var modeTags: ["forward", "reverse"]
    readonly property var upstreamTags: ["direct", "http", "https", "socks5"]
    // 正向模式没有路径可放令牌，不列出来。
    readonly property var authTags: reverse ? ["none", "basic", "token"] : ["none", "basic"]
    /// 用户选定的认证方式。切到正向模式时列表里可能没有它，切回来要还原。
    property string chosenAuth: "none"

    readonly property string mode: modeTags[modeBox.currentIndex]
    readonly property string upstreamKind: upstreamTags[upstreamBox.currentIndex]
    readonly property string authKind: authTags[authBox.currentIndex] || "none"
    readonly property bool reverse: mode === "reverse"

    /// 能跑、但多半不是本意的设置，边填边提醒。由核心判断，与规则卡片上的一致。
    readonly property var warnings: {
        if (!visible || !bridge)
            return []
        bridge.language
        return JSON.parse(bridge.ruleWarnings(JSON.stringify(collect())))
    }

    /// 把一条规则读进表单并打开对话框。id 为空取新建模板。
    function load(id) {
        editingId = id
        saving = false
        var r = JSON.parse(bridge.ruleJson(id))
        loaded = r
        nameField.text = r.name || ""
        idField.text = id
        modeBox.currentIndex = Math.max(0, modeTags.indexOf(r.mode || "reverse"))
        // listen 是 "host:port"，从最后一个冒号切，IPv6 的 "[::1]:8080" 也对。
        var listen = r.listen || ""
        var cut = listen.lastIndexOf(":")
        hostField.text = cut < 0 ? listen : listen.substring(0, cut)
        portField.text = cut < 0 ? "" : listen.substring(cut + 1)
        targetField.text = r.target || ""
        var up = r.upstream || {}
        upstreamBox.currentIndex = Math.max(0, upstreamTags.indexOf(up.kind || "direct"))
        upAddr.text = up.address || ""
        upUser.text = up.username || ""
        upPass.text = up.password || ""
        var auth = r.auth || {}
        chosenAuth = auth.kind || "none"
        authBox.currentIndex = Math.max(0, authTags.indexOf(chosenAuth))
        authUser.text = auth.username || ""
        authPass.text = auth.password || ""
        tokenField.text = auth.token || ""
        var tls = r.tls || {}
        certField.text = tls.cert || ""
        keyField.text = tls.key || ""
        upPass.hide()
        authPass.hide()
        tokenField.hide()
        original = snapshot()
        localError = ""
        open()
        scroll.ScrollBar.vertical.position = 0
        nameField.forceActiveFocus()
    }

    /// 各字段原样取，不经 collect()：那里会略去空项。
    function snapshot() {
        return JSON.stringify([
            nameField.text, idField.text, modeBox.currentIndex,
            hostField.text, portField.text, targetField.text,
            upstreamBox.currentIndex, upAddr.text, upUser.text, upPass.text,
            authBox.currentIndex, authUser.text, authPass.text, tokenField.text,
            certField.text, keyField.text
        ])
    }

    /// 取消或 Esc。填了一半的表单不该一按就没。
    function requestClose() {
        if (saving)
            return
        if (!dirty)
            close()
        else
            discardDialog.open()
    }

    function openNew() { load("") }
    function openExisting(id) { load(id) }

    /// 由名称推导 ID：只留字母数字与 -_，其余并成连字符；已被占用就加序号。
    /// 中文名什么都留不下，用 rule。
    function deriveId(name) {
        var base = name.toLowerCase().replace(/[^a-z0-9_-]+/g, "-")
                       .replace(/-+/g, "-").replace(/^-|-$/g, "") || "rule"
        var taken = JSON.parse(bridge.ruleMenuJson()).map(function (r) { return r.id })
        var id = base
        for (var n = 2; taken.indexOf(id) >= 0; n++)
            id = base + "-" + n
        return id
    }

    /// 目标地址没写协议时补上 https://：从别处抄来的往往只有主机名。
    function normalizedTarget() {
        var s = targetField.text.trim()
        return s === "" || s.indexOf("://") >= 0 ? s : "https://" + s
    }

    /// 规则里带 `kind` 的一节。同一类里没列在表单上的字段原样留着；换了类别，
    /// 旧类别的就不再适用。空的字段不写：核心那边是 deny_unknown_fields，也不收 null。
    function section(old, kind, fields) {
        var out = old && old.kind === kind ? old : { kind: kind }
        for (var name in fields) {
            if (fields[name] !== "")
                out[name] = fields[name]
            else
                delete out[name]
        }
        return out
    }

    /// 把表单写回读到的那条规则。
    function collect() {
        var r = JSON.parse(JSON.stringify(loaded))
        r.id = idField.text.trim()
        r.name = nameField.text.trim()
        r.mode = mode
        r.listen = hostField.text.trim() + ":" + portField.text.trim()
        var target = normalizedTarget()
        if (reverse && target !== "")
            r.target = target
        else if (reverse || loaded.mode === "reverse")
            delete r.target

        r.upstream = section(r.upstream, upstreamKind, upstreamKind === "direct" ? {} : {
            address: upAddr.text.trim(), username: upUser.text, password: upPass.text
        })
        // 有的代理只要用户名（把令牌写在那里），密码就是空的。
        if (r.upstream.username !== undefined && r.upstream.password === undefined)
            r.upstream.password = ""

        r.auth = section(r.auth, authKind, authKind === "basic"
            ? { username: authUser.text, password: authPass.text }
            : authKind === "token" ? { token: tokenField.text } : {})

        if (certField.text.trim() === "" && keyField.text.trim() === "")
            delete r.tls
        else
            r.tls = { cert: certField.text.trim(), key: keyField.text.trim() }
        return r
    }

    /// 界面自己查的那几项，返回空串表示没有问题。
    function checkLocal(r) {
        if (!/^[0-9]+$/.test(portField.text.trim()) || Number(portField.text) > 65535)
            return t("gui.port_invalid")
        if (hostField.text.trim() === "")
            return t("valid.listen_invalid")
        if (r.tls && (r.tls.cert === "" || r.tls.key === ""))
            return t("valid.tls_incomplete")
        return ""
    }

    function submit() {
        var r = collect()
        localError = checkLocal(r)
        if (localError !== "")
            return
        if (r.id === "")
            r.id = deriveId(nameField.text)
        saving = true
        savingId = r.id
        bridge.saveRule(JSON.stringify(r), editingId === "")
    }

    property string savingId: ""

    Connections {
        target: root.bridge
        // 存下了才关：写盘失败时表单还在，改好再存或者抄走都行。
        function onRuleSaved(error) {
            root.saving = false
            root.localError = error
            if (error === "") {
                root.close()
                root.saved(root.savingId)
            }
        }
        // 重新载入之后，「文件在别处改过」就不成立了，可以再存。
        function onConfigChanged() { root.localError = "" }
    }

    ConfirmDialog {
        id: discardDialog
        bridge: root.bridge
        message: root.t("gui.discard_confirm")
        acceptText: root.t("gui.discard")
        rejectText: root.t("gui.keep_editing")
        onAccepted: root.close()
    }

    modal: true
    parent: Overlay.overlay
    anchors.centerIn: parent
    // 比初版宽高各多 60：字号与控件都长了一圈，原尺寸下表单会一直要滚。
    width: Math.min(620, (parent ? parent.width : 620) - 40)
    height: Math.min(660, (parent ? parent.height : 660) - 40)
    padding: theme.pad
    // 不用自带的 CloseOnEscape：它直接关，来不及问要不要放弃改动。
    closePolicy: Popup.NoAutoClose

    background: Rectangle {
        color: theme.surface
        radius: theme.radius
        border.width: 1
        border.color: theme.borderStrong
    }

    // 没存下的原因与各条提醒就摆在按钮旁边：表单可以滚动，放在里面的话未必看得见。
    footer: Item {
        implicitHeight: footerColumn.implicitHeight + theme.pad * 2
        // 焦点在按钮上时，表单那边的 Esc 收不到。
        Keys.onEscapePressed: root.requestClose()

        ColumnLayout {
            id: footerColumn
            anchors.fill: parent
            anchors.margins: theme.pad
            spacing: theme.gap

            Text {
                visible: root.warnings.length > 0
                text: root.warnings.join("\n")
                color: theme.warning
                font.pixelSize: theme.fontSmall
                wrapMode: Text.WordWrap
                Layout.fillWidth: true
            }

            RowLayout {
                spacing: theme.gap
                Layout.fillWidth: true

                Text {
                    text: root.localError
                    color: theme.danger
                    font.pixelSize: theme.fontBody
                    wrapMode: Text.WrapAtWordBoundaryOrAnywhere
                    maximumLineCount: 4
                    elide: Text.ElideRight
                    Layout.fillWidth: true
                }

                // 重新载入不动表单，之后可以接着存。
                ActionButton {
                    text: root.t("gui.reload")
                    visible: root.localError !== "" && root.bridge !== null && root.bridge.configStale
                    onClicked: root.bridge.reloadConfig()
                }

                ActionButton {
                    text: root.t("gui.cancel")
                    enabled: !root.saving
                    onClicked: root.requestClose()
                }

                ActionButton {
                    text: root.t("gui.save")
                    variant: "primary"
                    enabled: !root.saving
                    onClicked: root.submit()
                }
            }
        }
    }

    header: Item {
        implicitHeight: 52

        Text {
            anchors.fill: parent
            anchors.leftMargin: theme.pad
            anchors.rightMargin: theme.pad
            text: root.editingId === "" ? root.t("gui.new_rule_title")
                                        : root.t("gui.edit_rule")
            color: theme.body
            font.pixelSize: theme.fontLarge
            verticalAlignment: Text.AlignVCenter
            elide: Text.ElideRight
        }
    }

    contentItem: ScrollView {
        id: scroll
        clip: true
        contentWidth: availableWidth

        ColumnLayout {
            width: scroll.availableWidth
            spacing: theme.gap

            Keys.onEscapePressed: root.requestClose()
            // 输入框里按回车即保存。
            Keys.onReturnPressed: if (!root.saving) root.submit()
            Keys.onEnterPressed: if (!root.saving) root.submit()

            FieldRow {
                label: root.t("gui.name")
                Layout.fillWidth: true
                LineInput { id: nameField; Layout.fillWidth: true }
            }

            FieldRow {
                label: root.t("gui.mode")
                hint: root.t(root.reverse ? "gui.mode_reverse_hint" : "gui.mode_forward_hint")
                Layout.fillWidth: true
                Dropdown {
                    id: modeBox
                    model: root.modeTags
                    labels: [root.t("gui.mode_forward"), root.t("gui.mode_reverse")]
                    Layout.preferredWidth: 230
                }
                Item { Layout.fillWidth: true }
            }

            FieldRow {
                label: root.t("gui.listen_host")
                hint: root.t("gui.listen_hint")
                Layout.fillWidth: true
                LineInput {
                    id: hostField
                    placeholderText: "127.0.0.1"
                    Layout.fillWidth: true
                }
                Text {
                    text: root.t("gui.listen_port")
                    // 和 FieldRow 的标签同一个角色，配色也该一致。
                    color: theme.body
                    font.pixelSize: theme.fontBody
                    verticalAlignment: Text.AlignVCenter
                    Layout.leftMargin: theme.gap
                }
                LineInput {
                    id: portField
                    // 端口只收数字：把「不合法」挡在输入阶段，省一次校验往返。
                    validator: IntValidator { bottom: 0; top: 65535 }
                    inputMethodHints: Qt.ImhDigitsOnly
                    // 五位端口号在 13px 下约 40px，加上左右各 10 的内边距取 84。
                    Layout.preferredWidth: 84
                }
            }

            FieldRow {
                label: root.t("gui.target")
                visible: root.reverse
                Layout.fillWidth: true
                LineInput {
                    id: targetField
                    placeholderText: "https://api.anthropic.com"
                    Layout.fillWidth: true
                }
            }

            FieldRow {
                label: root.t("gui.upstream_kind")
                hint: root.upstreamKind === "direct" ? root.t("gui.upstream_hint") : ""
                Layout.fillWidth: true
                Dropdown {
                    id: upstreamBox
                    model: root.upstreamTags
                    labels: [root.t("gui.upstream_none"), root.t("upstream.http"),
                             root.t("upstream.https"), root.t("upstream.socks5")]
                    Layout.preferredWidth: 230
                }
                Item { Layout.fillWidth: true }
            }

            FieldRow {
                label: root.t("gui.upstream_address")
                visible: root.upstreamKind !== "direct"
                Layout.fillWidth: true
                LineInput {
                    id: upAddr
                    placeholderText: "127.0.0.1:7890"
                    Layout.fillWidth: true
                }
            }

            FieldRow {
                label: root.t("gui.upstream_username")
                hint: root.t("gui.optional_pair")
                visible: root.upstreamKind !== "direct"
                Layout.fillWidth: true
                LineInput { id: upUser; Layout.fillWidth: true }
            }

            FieldRow {
                label: root.t("gui.upstream_password")
                visible: root.upstreamKind !== "direct"
                Layout.fillWidth: true
                PasswordInput {
                    id: upPass
                    bridge: root.bridge
                    Layout.fillWidth: true
                }
            }

            FieldRow {
                label: root.t("gui.auth_kind")
                hint: root.reverse && root.authKind === "basic" ? root.t("gui.basic_reverse_hint") : ""
                Layout.fillWidth: true
                Dropdown {
                    id: authBox
                    model: root.authTags
                    labels: [root.t("gui.auth_none"), root.t("auth.basic"), root.t("auth.token")]
                    Layout.preferredWidth: 230
                    onActivated: root.chosenAuth = root.authKind
                    // 换了模式，可选项随之增减，ComboBox 会跳回第一项。
                    onModelChanged: currentIndex = Math.max(0, root.authTags.indexOf(root.chosenAuth))
                }
                Item { Layout.fillWidth: true }
            }

            FieldRow {
                label: root.t("gui.auth_username")
                visible: root.authKind === "basic"
                Layout.fillWidth: true
                LineInput { id: authUser; Layout.fillWidth: true }
            }

            FieldRow {
                label: root.t("gui.auth_password")
                visible: root.authKind === "basic"
                Layout.fillWidth: true
                PasswordInput {
                    id: authPass
                    bridge: root.bridge
                    Layout.fillWidth: true
                }
            }

            FieldRow {
                label: root.t("gui.auth_token")
                hint: root.t("gui.token_hint")
                visible: root.authKind === "token"
                Layout.fillWidth: true
                PasswordInput {
                    id: tokenField
                    bridge: root.bridge
                    Layout.fillWidth: true
                }
            }

            // 入站 TLS，两种模式都适用：反向模式是 HTTPS 服务端，正向模式是 HTTPS 代理。
            Text {
                text: root.t("gui.tls_section")
                // 分节标题，用正文色加粗；muted 小字在这里会被当成脚注忽略掉。
                color: theme.body
                font.pixelSize: theme.fontBody
                font.weight: Font.DemiBold
                Layout.fillWidth: true
                Layout.topMargin: theme.gap
            }

            Rectangle {
                implicitHeight: 1
                color: theme.border
                Layout.fillWidth: true
                Layout.bottomMargin: theme.gap / 2
            }

            FieldRow {
                label: root.t("gui.tls_cert")
                hint: root.t("gui.optional_pair")
                Layout.fillWidth: true
                LineInput {
                    id: certField
                    placeholderText: Qt.platform.os === "windows" ? "C:\\certs\\site.pem" : "/etc/ssl/site.pem"
                    Layout.fillWidth: true
                }
            }

            FieldRow {
                label: root.t("gui.tls_key")
                Layout.fillWidth: true
                LineInput {
                    id: keyField
                    placeholderText: Qt.platform.os === "windows" ? "C:\\certs\\site.key" : "/etc/ssl/site.key"
                    Layout.fillWidth: true
                }
            }

            Rectangle {
                implicitHeight: 1
                color: theme.border
                Layout.fillWidth: true
                Layout.topMargin: theme.gap / 2
                Layout.bottomMargin: theme.gap / 2
            }

            FieldRow {
                label: root.t("gui.rule_id")
                // 提示只在新建时有意义：改 ID 等于换一条规则，编辑时锁住。
                hint: root.editingId === "" ? root.t("gui.rule_id_hint") : ""
                Layout.fillWidth: true
                LineInput {
                    id: idField
                    readOnly: root.editingId !== ""
                    opacity: readOnly ? 0.6 : 1.0
                    Layout.fillWidth: true
                }
            }
        }
    }
}
