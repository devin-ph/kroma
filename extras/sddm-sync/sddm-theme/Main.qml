pragma ComponentBehavior: Bound
// The login screen (docs/adr/0001, DESIGN.md §6.5): mirrors the lock screen's Washi, Shoji & Ink
// layout (~/.config/hypr/hyprlock.conf) verbatim over the last activated wallpaper, blurred by
// theme-update. Colours, polarity and surface policy come from theme.conf.user, a link to the
// generation wallust-sddm-sync last published (/var/lib/sddm-theme/current/theme.conf).
//
// Typography: horizontal "HH : mm" in light-weight Lora (zero ornamental rules or dividers),
// quiet weekday & date in Be Vietnam Pro, and a 1 px quiet Washi password pill with breathEase
// motion over a polarity-adaptive radial aperture veil.
import QtQuick

Rectangle {
    id: root
    width: 1920
    height: 1080

    readonly property real pt: 96 / 72
    readonly property string polarity: String(config.polarity || "dark").toLowerCase()
    readonly property bool isLight: polarity === "light"

    readonly property color cBackground: config.background || "#1d1b19"
    readonly property color cSurface: config.surface || "#282522"
    readonly property color cForeground: config.foreground || "#e6e1db"
    readonly property color cForegroundBright: config.foreground_bright || cForeground
    readonly property color cForegroundMuted: config.foreground_muted || "#9e9890"
    readonly property color cAccent: config.accent || "#b89878"
    readonly property color cAccentAlt: config.accent_alt || "#9a8c74"
    readonly property color cOnAccent: config.on_accent || "#1a1714"
    readonly property color cBorderActive: config.border_active || "#8c7a68"
    readonly property color cError: config.error || "#d97b73"
    readonly property color cShadow: config.shadow || "#0b0a09"

    readonly property real scrimAlpha: clamp01(config.scrim_alpha, isLight ? 0.44 : 0.36)
    readonly property real washiAlpha: clamp01(config.washi_alpha, isLight ? 0.84 : 0.90)
    readonly property real veilAlpha: clamp01(config.veil_alpha, isLight ? 0.74 : 0.80)

    readonly property string fontDisplay: "Lora"
    readonly property string fontUi: "Be Vietnam Pro"
    readonly property var breathCurve: [0.22, 1.0, 0.36, 1.0, 1.0, 1.0]

    property var users: []
    property int userIndex: 0
    property string userName: ""
    property var sessions: []
    property int sessionIndex: sessionModel.lastIndex >= 0 ? sessionModel.lastIndex : 0
    property string sessionName: ""

    property bool checking: false
    property bool failed: false
    property int attempts: 0
    property date now: new Date()

    function clamp01(raw, fallback) {
        const value = Number(raw)
        return isFinite(value) && value >= 0 && value <= 1 ? value : fallback
    }

    function withAlpha(col, alpha) {
        return Qt.rgba(col.r, col.g, col.b, alpha)
    }

    function selectUser(idx) {
        if (users.length === 0)
            return
        userIndex = ((idx % users.length) + users.length) % users.length
        userName = users[userIndex]
    }

    function selectSession(idx) {
        if (sessions.length === 0)
            return
        sessionIndex = ((idx % sessions.length) + sessions.length) % sessions.length
        sessionName = sessions[sessionIndex]
    }

    color: cBackground

    // Collect users from SDDM's userModel (defaulting to lastIndex, else first).
    Repeater {
        model: userModel
        delegate: Item {
            required property int index
            required property string name
            Component.onCompleted: {
                const next = root.users.slice()
                next[index] = name
                root.users = next
                if (index === userModel.lastIndex || (root.userName === "" && index === 0)) {
                    root.userIndex = index
                    root.userName = name
                }
            }
        }
    }

    // Collect sessions from SDDM's sessionModel.
    Repeater {
        model: sessionModel
        delegate: Item {
            required property int index
            required property string name
            Component.onCompleted: {
                const next = root.sessions.slice()
                next[index] = name
                root.sessions = next
                if (index === root.sessionIndex || (root.sessionName === "" && index === 0)) {
                    root.sessionName = name
                }
            }
        }
    }

    Connections {
        target: sddm
        function onLoginFailed() {
            root.checking = false
            root.failed = true
            root.attempts += 1
            password.text = ""
            failTimer.restart()
        }
        function onLoginSucceeded() {
            root.checking = false
        }
    }

    Timer {
        interval: 1000
        running: true
        repeat: true
        onTriggered: root.now = new Date()
    }

    // Blurred wallpaper staged by theme-update.
    Image {
        anchors.fill: parent
        source: config.wallpaper ? "file://" + config.wallpaper : ""
        fillMode: Image.PreserveAspectCrop
        horizontalAlignment: Image.AlignHCenter
        verticalAlignment: Image.AlignVCenter
        cache: false
        smooth: true
    }

    // Polarity-adaptive radial aperture veil (DESIGN.md §6.5): calmer behind the central
    // editorial typography, feathering softly toward the wallpaper edges.
    Canvas {
        id: radialVeil
        anchors.fill: parent
        onWidthChanged: requestPaint()
        onHeightChanged: requestPaint()
        onPaint: {
            const ctx = getContext("2d")
            ctx.clearRect(0, 0, width, height)
            const cx = width * 0.5
            const cy = height * 0.44
            const radius = Math.hypot(width, height) * 0.62
            const r = Math.round(root.cBackground.r * 255)
            const g = Math.round(root.cBackground.g * 255)
            const b = Math.round(root.cBackground.b * 255)
            const aCenter = root.scrimAlpha
            const aMid = root.scrimAlpha * 0.78
            const aEdge = root.scrimAlpha * 0.48
            const grad = ctx.createRadialGradient(cx, cy, 0, cx, cy, radius)
            grad.addColorStop(0.0, "rgba(" + r + "," + g + "," + b + "," + aCenter.toFixed(3) + ")")
            grad.addColorStop(0.52, "rgba(" + r + "," + g + "," + b + "," + aMid.toFixed(3) + ")")
            grad.addColorStop(1.0, "rgba(" + r + "," + g + "," + b + "," + aEdge.toFixed(3) + ")")
            ctx.fillStyle = grad
            ctx.fillRect(0, 0, width, height)
        }
    }

    // Silk & Breath fade-in (500 ms, breathEase).
    Item {
        id: content
        anchors.fill: parent
        opacity: 0
        Component.onCompleted: opacity = 1
        Behavior on opacity {
            NumberAnimation {
                duration: 500
                easing.type: Easing.BezierSpline
                easing.bezierCurve: root.breathCurve
            }
        }

        // Horizontal editorial clock in light-weight Lora (zero ornamental rules or dividers).
        Text {
            id: clock
            anchors.horizontalCenter: parent.horizontalCenter
            anchors.verticalCenter: parent.verticalCenter
            anchors.verticalCenterOffset: -110
            text: Qt.formatTime(root.now, "HH : mm")
            color: root.cForegroundBright
            font.family: root.fontDisplay
            font.weight: Font.Normal
            font.pixelSize: Math.round(96 * root.pt)
            style: Text.Normal
        }

        // Quiet weekday and date line below in Be Vietnam Pro.
        Text {
            id: dateLine
            anchors.horizontalCenter: parent.horizontalCenter
            anchors.verticalCenter: parent.verticalCenter
            anchors.verticalCenterOffset: -24
            text: Qt.locale().toString(root.now, "dddd, dd MMMM")
            color: root.cForegroundMuted
            font.family: root.fontUi
            font.weight: Font.Normal
            font.letterSpacing: 1.4
            font.pixelSize: Math.round(15 * root.pt)
        }

        // Quiet 1 px Washi password pill (rests softly until hovered or typed into).
        Rectangle {
            id: field
            width: 280
            height: 46
            anchors.horizontalCenter: parent.horizontalCenter
            anchors.bottom: parent.bottom
            anchors.bottomMargin: 112
            radius: 23
            border.width: 1
            border.color: root.failed
                          ? root.cError
                          : root.checking
                            ? root.cAccent
                            : root.withAlpha(root.cBorderActive,
                                             fieldMouse.containsMouse || password.text.length > 0 ? 0.65 : 0.42)
            color: root.withAlpha(root.cSurface, root.washiAlpha)
            opacity: password.text.length > 0 || root.checking || root.failed
                     || fieldMouse.containsMouse || idle.running ? 1.0 : 0.55

            Behavior on opacity {
                NumberAnimation {
                    duration: 380
                    easing.type: Easing.BezierSpline
                    easing.bezierCurve: root.breathCurve
                }
            }
            Behavior on border.color {
                ColorAnimation { duration: 180 }
            }

            MouseArea {
                id: fieldMouse
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.IBeamCursor
                onClicked: password.forceActiveFocus()
            }

            Timer {
                id: idle
                interval: 2000
                running: true
            }

            Timer {
                id: failTimer
                interval: 2200
                onTriggered: root.failed = false
            }

            TextInput {
                id: password
                anchors.fill: parent
                opacity: 0
                focus: true
                echoMode: TextInput.Password
                enabled: !root.checking
                onTextChanged: idle.restart()
                Keys.onPressed: function (event) {
                    idle.restart()
                    if (root.failed && event.key !== Qt.Key_Return && event.key !== Qt.Key_Enter)
                        root.failed = false
                }
                onAccepted: {
                    if (root.userName === "" || root.checking)
                        return
                    root.checking = true
                    sddm.login(root.userName, password.text, root.sessionIndex)
                }
            }

            // Smoothly blooming password dots.
            Row {
                id: dots
                readonly property int dotSize: Math.round(0.22 * (field.height - 2 * field.border.width))
                anchors.centerIn: parent
                spacing: Math.round(0.55 * dotSize)
                visible: password.text.length > 0
                Repeater {
                    model: Math.min(password.text.length, Math.floor((field.width - 44) / (dots.dotSize * 1.55)))
                    delegate: Rectangle {
                        width: dots.dotSize
                        height: dots.dotSize
                        radius: dots.dotSize / 2
                        color: root.cForeground
                        scale: 0.5
                        Component.onCompleted: scale = 1.0
                        Behavior on scale {
                            NumberAnimation {
                                duration: 220
                                easing.type: Easing.BezierSpline
                                easing.bezierCurve: root.breathCurve
                            }
                        }
                    }
                }
            }

            Text {
                anchors.centerIn: parent
                visible: password.text.length === 0
                text: root.failed
                      ? "Authentication failed (" + root.attempts + ")"
                      : root.checking ? "Signing in…" : "Password"
                color: root.failed ? root.cError : root.cForegroundMuted
                font.family: root.fontUi
                font.italic: root.failed
                font.weight: Font.Normal
                font.pixelSize: 14
            }
        }

        // Quiet bottom bar: user & session selectors on the left, subtle power controls on the right.
        Item {
            id: footer
            anchors.left: parent.left
            anchors.right: parent.right
            anchors.bottom: parent.bottom
            anchors.leftMargin: 36
            anchors.rightMargin: 36
            anchors.bottomMargin: 28
            height: 32

            Row {
                anchors.left: parent.left
                anchors.verticalCenter: parent.verticalCenter
                spacing: 10

                // User selector pill
                Rectangle {
                    visible: root.userName.length > 0
                    height: 30
                    width: userLabel.implicitWidth + 24
                    radius: 15
                    color: userMouse.containsMouse
                           ? root.withAlpha(root.cSurface, root.washiAlpha)
                           : root.withAlpha(root.cSurface, root.veilAlpha * 0.55)
                    border.width: 1
                    border.color: root.withAlpha(root.cBorderActive, userMouse.containsMouse ? 0.45 : 0.18)
                    Behavior on color { ColorAnimation { duration: 160 } }

                    Text {
                        id: userLabel
                        anchors.centerIn: parent
                        text: root.userName
                        color: userMouse.containsMouse ? root.cForegroundBright : root.cForeground
                        font.family: root.fontUi
                        font.pixelSize: 13
                    }

                    MouseArea {
                        id: userMouse
                        anchors.fill: parent
                        hoverEnabled: true
                        enabled: root.users.length > 1
                        cursorShape: root.users.length > 1 ? Qt.PointingHandCursor : Qt.ArrowCursor
                        onClicked: {
                            root.selectUser(root.userIndex + 1)
                            password.forceActiveFocus()
                        }
                    }
                }

                // Session selector pill
                Rectangle {
                    visible: root.sessionName.length > 0
                    height: 30
                    width: sessionLabel.implicitWidth + 24
                    radius: 15
                    color: sessionMouse.containsMouse
                           ? root.withAlpha(root.cSurface, root.washiAlpha)
                           : root.withAlpha(root.cSurface, root.veilAlpha * 0.55)
                    border.width: 1
                    border.color: root.withAlpha(root.cBorderActive, sessionMouse.containsMouse ? 0.45 : 0.18)
                    Behavior on color { ColorAnimation { duration: 160 } }

                    Text {
                        id: sessionLabel
                        anchors.centerIn: parent
                        text: root.sessionName
                        color: sessionMouse.containsMouse ? root.cForegroundBright : root.cForegroundMuted
                        font.family: root.fontUi
                        font.pixelSize: 13
                    }

                    MouseArea {
                        id: sessionMouse
                        anchors.fill: parent
                        hoverEnabled: true
                        enabled: root.sessions.length > 1
                        cursorShape: root.sessions.length > 1 ? Qt.PointingHandCursor : Qt.ArrowCursor
                        onClicked: {
                            root.selectSession(root.sessionIndex + 1)
                            password.forceActiveFocus()
                        }
                    }
                }
            }

            Row {
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                spacing: 8

                // Subtle power pills
                Repeater {
                    model: [
                        { label: "Sleep", enabled: sddm.canSuspend, action: "suspend" },
                        { label: "Reboot", enabled: sddm.canReboot, action: "reboot" },
                        { label: "Power off", enabled: sddm.canPowerOff, action: "poweroff" }
                    ]
                    delegate: Rectangle {
                        id: actionPill
                        required property var modelData
                        visible: modelData.enabled
                        height: 30
                        width: actionLabel.implicitWidth + 22
                        radius: 15
                        color: actionMouse.containsMouse
                               ? root.withAlpha(root.cSurface, root.washiAlpha)
                               : root.withAlpha(root.cSurface, root.veilAlpha * 0.45)
                        border.width: 1
                        border.color: root.withAlpha(root.cBorderActive, actionMouse.containsMouse ? 0.45 : 0.16)
                        Behavior on color { ColorAnimation { duration: 160 } }

                        Text {
                            id: actionLabel
                            anchors.centerIn: parent
                            text: actionPill.modelData.label
                            color: actionMouse.containsMouse ? root.cForegroundBright : root.cForegroundMuted
                            font.family: root.fontUi
                            font.pixelSize: 13
                        }

                        MouseArea {
                            id: actionMouse
                            anchors.fill: parent
                            hoverEnabled: true
                            cursorShape: Qt.PointingHandCursor
                            onClicked: {
                                if (actionPill.modelData.action === "suspend")
                                    sddm.suspend()
                                else if (actionPill.modelData.action === "reboot")
                                    sddm.reboot()
                                else if (actionPill.modelData.action === "poweroff")
                                    sddm.powerOff()
                            }
                        }
                    }
                }
            }
        }
    }

    Component.onCompleted: password.forceActiveFocus()
}
