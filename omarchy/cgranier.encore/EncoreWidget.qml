import QtQuick
import Quickshell.Io
import qs.Commons
import qs.Ui

// Encore on the bar: the name of the layout restored last, read from
// `encore restored`. A click runs encore-menu (pick a layout to restore,
// or save the current one); a right click opens the Encore window. All the
// work is done by the encore CLI and encore-menu.
BarWidget {
  id: root
  moduleName: "cgranier.encore"

  readonly property string encoreCommand: String(setting("encoreCommand", "encore"))
  readonly property string menuCommand: String(setting("menuCommand", "encore-menu"))
  readonly property int refreshSeconds: Math.max(1, Number(setting("refreshIntervalSec", 5)) || 5)

  // Empty until a restore has been recorded (or after that layout is deleted).
  property string layoutName: ""

  // encore only prints valid layout names, but the output is still checked
  // before it reaches the bar: one line, the characters a name may hold.
  function parseName(text) {
    var name = String(text || "").trim()
    return /^[A-Za-z0-9_-]{1,64}$/.test(name) ? name : ""
  }

  function refresh() {
    if (!readProc.running) readProc.running = true
  }

  Process {
    id: readProc
    command: [root.encoreCommand, "restored"]
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: root.layoutName = root.parseName(text)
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
    // A vertical bar has no room for a name: the glyph, with the name in
    // the tooltip.
    text: root.layoutName !== "" && !root.vertical ? root.layoutName : "󰕮"
    fontSize: root.layoutName !== "" && !root.vertical ? Style.font.caption : Style.bar.iconFont
    horizontalMargin: 6
    tooltipText: (root.layoutName !== "" ? "Layout: " + root.layoutName : "No layout restored yet")
      + "\nClick: restore or save a layout\nRight-click: Encore window"
    onPressed: function(button) {
      if (!root.bar) return
      if (button === Qt.RightButton) root.bar.run("encore-ui")
      else root.bar.run(root.menuCommand)
    }
  }
}
