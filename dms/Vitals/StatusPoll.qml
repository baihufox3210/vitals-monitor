import QtQuick

// Pages are unloaded when another one is selected, so this only runs while its page is showing.
Timer {
    required property var session
    interval: 2000
    repeat: true
    triggeredOnStart: true
    running: session.live
    onTriggered: session.refreshStatus()
}
