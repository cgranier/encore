import QtQuick
import Quickshell.Io
import qs.Commons
import qs.Ui

// Encore on the bar: icon-only button so long layout names never crowd the
// bar. Hovering shows the active layout (from `encore restored`), latest
// autosave (`last`), and saved/backup counts (from `encore list`). Click runs
// encore-menu; right-click opens the Encore window.
BarWidget {
  id: root
  moduleName: "cgranier.encore"

  readonly property string encoreCommand: String(setting("encoreCommand", "encore"))
  readonly property string menuCommand: String(setting("menuCommand", "encore-menu"))
  readonly property int refreshSeconds: Math.max(1, Number(setting("refreshIntervalSec", 5)) || 5)

  // Empty until a restore has been recorded (or after that layout is deleted).
  property string layoutName: ""
  property int activeWindows: -1
  property bool hasAutosave: false
  property int autosaveWindows: 0
  property string autosaveTime: ""
  property int savedCount: 0
  property int backupCount: 0
  property bool hasSkipped: false

  // encore only prints valid layout names, but the output is still checked
  // before it reaches the UI: one line, the characters a name may hold.
  function parseName(text) {
    var name = String(text || "").trim()
    return /^[A-Za-z0-9_-]{1,64}$/.test(name) ? name : ""
  }

  function formatSavedTime(ts) {
    var m = /^(\d{4})-(\d{2})-(\d{2})\s+(\d{2}:\d{2})$/.exec(ts)
    if (!m) return ts
    var now = new Date()
    var pad = function(n) { return n < 10 ? "0" + n : String(n) }
    var today = now.getFullYear() + "-" + pad(now.getMonth() + 1) + "-" + pad(now.getDate())
    return (m[1] + "-" + m[2] + "-" + m[3] === today) ? m[4] : ts
  }

  function plural(n, one, other) {
    return n + " " + (n === 1 ? one : other)
  }

  function parseList(text) {
    var lines = String(text || "").split(/\r?\n/)
    var activeWin = -1
    var foundAuto = false
    var autoWin = 0
    var autoTime = ""
    var saved = 0
    var backups = 0
    var skipped = false

    for (var i = 0; i < lines.length; i++) {
      var m = /^([A-Za-z0-9_-]{1,64})\s+(\d+)\s+windows\s+(\d{4}-\d{2}-\d{2}\s+\d{2}:\d{2})$/.exec(lines[i].trim())
      if (!m) continue
      var name = m[1]
      var count = Number(m[2])
      var when = m[3]

      if (root.layoutName !== "" && name === root.layoutName) activeWin = count
      if (name === "last") {
        foundAuto = true
        autoWin = count
        autoTime = when
      } else if (/^last-[1-3]$/.test(name)) {
        backups++
      } else if (name === "last-skipped") {
        skipped = true
      } else {
        saved++
      }
    }

    root.activeWindows = activeWin
    root.hasAutosave = foundAuto
    root.autosaveWindows = autoWin
    root.autosaveTime = autoTime
    root.savedCount = saved
    root.backupCount = backups
    root.hasSkipped = skipped
  }

  function buildTooltip() {
    var lines = []
    if (root.layoutName !== "") {
      var activeLine = "Active: " + root.layoutName
      if (root.activeWindows >= 0) activeLine += " (" + plural(root.activeWindows, "window", "windows") + ")"
      lines.push(activeLine)
    } else {
      lines.push("Encore · no active layout")
    }

    if (root.hasAutosave) {
      lines.push("Autosave: " + plural(root.autosaveWindows, "window", "windows") + " · " + formatSavedTime(root.autosaveTime))
    } else if (root.savedCount === 0 && root.backupCount === 0) {
      lines.push("No layouts saved yet")
    }

    var counts = []
    if (root.savedCount > 0) counts.push(root.savedCount + " saved")
    if (root.backupCount > 0) counts.push(plural(root.backupCount, "backup", "backups"))
    if (root.hasSkipped) counts.push("last-skipped")
    if (counts.length > 0) lines.push("Layouts: " + counts.join(" · "))

    lines.push("Click: layouts · Right-click: Encore")
    return lines.join("\n")
  }

  function refresh() {
    if (!restoredProc.running) restoredProc.running = true
  }

  Process {
    id: restoredProc
    command: [root.encoreCommand, "restored"]
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: {
        root.layoutName = root.parseName(text)
        if (!listProc.running) listProc.running = true
      }
    }
  }

  Process {
    id: listProc
    command: [root.encoreCommand, "list"]
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: root.parseList(text)
    }
  }

  Timer {
    interval: root.refreshSeconds * 1000
    running: true
    repeat: true
    triggeredOnStart: true
    onTriggered: root.refresh()
  }

  implicitWidth: button.implicitWidth
  implicitHeight: button.implicitHeight

  WidgetButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    text: "󰕮"
    fontSize: Style.bar.iconFont
    tooltipText: root.buildTooltip()
    onTooltipHoveredChanged: if (tooltipHovered) root.refresh()
    onTooltipTextChanged: if (tooltipHovered && root.bar) root.bar.showTooltip(button, tooltipText)
    onPressed: function(mouseButton) {
      if (!root.bar) return
      if (mouseButton === Qt.RightButton) root.bar.run("encore-ui")
      else root.bar.run(root.menuCommand)
    }
  }
}
