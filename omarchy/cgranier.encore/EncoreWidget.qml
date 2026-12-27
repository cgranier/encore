import QtQuick
import Quickshell.Io
import qs.Commons
import qs.Commons as Commons
import qs.Ui

// Encore on the bar: icon-only button so long layout names never crowd the
// bar. Hover shows active layout, autosave, watcher status, and layout counts.
// Left-click opens a PopupCard (or runs encore-menu if clickBehavior is "menu");
// right-click opens encore-ui.
BarWidget {
  id: root
  moduleName: "cgranier.encore"

  readonly property string encoreCommand: String(setting("encoreCommand", "encore"))
  readonly property string menuCommand: String(setting("menuCommand", "encore-menu"))
  readonly property string uiCommand: String(setting("uiCommand", "encore-ui"))
  readonly property string clickBehavior: String(setting("clickBehavior", "popup"))
  readonly property int refreshSeconds: Math.max(5, Number(setting("refreshIntervalSec", 15)) || 15)
  readonly property int hoverDuration: typeof Style.duration === "function" ? Style.duration(150) : 150

  property bool popupOpen: false
  property string layoutName: ""
  property bool watcherRunning: false
  property bool restoreActive: false
  property bool sessionEnding: false
  property int activeWindows: -1
  property bool hasAutosave: false
  property int autosaveWindows: 0
  property string autosaveTime: ""
  property int savedCount: 0
  property int backupCount: 0
  property bool hasSkipped: false
  property bool hasPrevious: false
  property int previousWindows: 0
  property string previousTime: ""
  property string monitorProfile: ""
  property bool showBackups: false
  property int selectedIndex: 0
  property string filterText: ""
  property bool filtering: false
  property string currentVersion: ""
  property string latestVersion: ""
  property bool updateAvailable: false
  property bool updateChecking: false
  property bool updateCheckedThisOpen: false
  // Bounded list of `{ name, kind, windows, workspaces, icons, savedLocal }` for the PopupCard.
  property var layoutEntries: []
  property var backupEntries: []

  function filteredEntries() {
    var q = String(root.filterText || "").trim().toLowerCase()
    if (q === "") return root.layoutEntries
    var out = []
    for (var i = 0; i < root.layoutEntries.length; i++) {
      if (root.layoutEntries[i].name.toLowerCase().indexOf(q) >= 0)
        out.push(root.layoutEntries[i])
    }
    return out
  }

  function clampSelection() {
    var items = filteredEntries()
    if (items.length === 0) root.selectedIndex = 0
    else if (root.selectedIndex >= items.length) root.selectedIndex = items.length - 1
    else if (root.selectedIndex < 0) root.selectedIndex = 0
  }

  onPopupOpenChanged: {
    if (popupOpen) {
      root.filterText = ""
      root.filtering = false
      root.selectedIndex = 0
      keyScope.forceActiveFocus()
      if (!root.updateCheckedThisOpen) {
        root.updateCheckedThisOpen = true
        root.checkUpdate(false)
      }
    } else {
      root.updateCheckedThisOpen = false
    }
  }

  // A static Commons.Translations declaration prevents older Omarchy 4
  // shells from loading the entire widget, even when it isn't visible.
  readonly property var strings: {
    if (typeof Commons.Translations !== "undefined") {
      const component = Qt.createComponent("qs.Commons", "Translations", Component.PreferSynchronous, root)
      if (component.status === Component.Ready)
        return component.createObject(root, { directory: Qt.resolvedUrl("i18n") }) || english
    }
    return english
  }

  FileView {
    id: english
    path: root.strings === english ? Qt.resolvedUrl("i18n/en.json") : ""
    blockAllReads: true
    preload: false
    readonly property var catalog: {
      if (!path) return {}
      try { return JSON.parse(text()) } catch (e) { return {} }
    }
    function t(key) { return catalog[key] || key }
    function tn(key, n) {
      const forms = catalog[key]
      return forms ? (n === 1 ? forms.one : forms.other) : key
    }
  }

  function formatNumber(n) {
    return typeof Commons.I18n === "undefined" ? String(n) : Commons.I18n.formatNumber(n)
  }

  function close() {
    popupOpen = false
  }

  function safeName(text) {
    var name = String(text || "").trim()
    return /^[A-Za-z0-9_-]{1,64}$/.test(name) ? name : ""
  }

  // Neutralize markup-shaped text before passing into any Omarchy-owned sink.
  function plain(text) {
    return String(text || "").replace(/[<>]/g, "")
  }

  function formatSavedTime(ts) {
    var m = /^(\d{4})-(\d{2})-(\d{2})\s+(\d{2}:\d{2})$/.exec(String(ts || ""))
    if (!m) return plain(ts)
    var now = new Date()
    var pad = function(n) { return n < 10 ? "0" + n : String(n) }
    var today = now.getFullYear() + "-" + pad(now.getMonth() + 1) + "-" + pad(now.getDate())
    if (m[1] + "-" + m[2] + "-" + m[3] === today) return m[4]
    var months = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"]
    var mon = months[Math.max(0, Math.min(11, parseInt(m[2], 10) - 1))]
    var day = parseInt(m[3], 10)
    return mon + " " + day + ", " + m[4]
  }

  function formatWindows(n) {
    return strings.tn("window", n).arg(formatNumber(n))
  }

  function iconForClass(cls) {
    var low = String(cls || "").toLowerCase()
    if (low.indexOf("x.com") >= 0 || low.indexOf("twitter.com") >= 0) return "𝕏"
    if (low.indexOf("github.com") >= 0) return "󰊤"
    if (low.indexOf("youtube.com") >= 0) return "󰗃"
    if (low.indexOf("discord") >= 0) return "󰙯"
    if (low.indexOf("slack") >= 0) return "󰒱"
    if (low.indexOf("spotify") >= 0) return "󰓇"
    if (low.indexOf("hub") >= 0 || low.indexOf("obsidian") >= 0) return "󱞁"
    if (low.indexOf("chrome-") === 0 || low.indexOf("brave-") === 0 || low.indexOf("crx_") === 0) return "󰖟"
    if (low.indexOf("firefox") >= 0 || low.indexOf("librewolf") >= 0 || low === "zen" || low.indexOf("zen-") === 0) return "󰈹"
    if (low.indexOf("chrome") >= 0 || low.indexOf("chromium") >= 0 || low.indexOf("brave") >= 0 || low.indexOf("vivaldi") >= 0 || low.indexOf("opera") >= 0 || low.indexOf("edge") >= 0) return "󰊯"
    if (low.indexOf("foot") >= 0 || low.indexOf("alacritty") >= 0 || low.indexOf("kitty") >= 0 || low.indexOf("ghostty") >= 0 || low.indexOf("wezterm") >= 0 || low.indexOf("herdr") >= 0 || low.indexOf("terminal") >= 0 || low.indexOf("tui.") === 0) return ""
    if (low.indexOf("code") >= 0 || low.indexOf("cursor") >= 0 || low.indexOf("zed") >= 0 || low.indexOf("sublime") >= 0 || low === "plain" || low === "omawrite") return "󰨞"
    if (low === "folio" || low.indexOf("nautilus") >= 0 || low.indexOf("dolphin") >= 0 || low.indexOf("thunar") >= 0 || low.indexOf("nemo") >= 0) return "󰉋"
    if (low.indexOf("steam") >= 0) return "󰓓"
    if (low.indexOf("mpv") >= 0 || low.indexOf("vlc") >= 0 || low.indexOf("obs") >= 0 || low.indexOf("omacut") >= 0) return "󰕧"
    return "󰣆"
  }

  function iconStripForClasses(classes) {
    if (!Array.isArray(classes)) return ""
    var seen = []
    for (var i = 0; i < classes.length && seen.length < 5; i++) {
      var ic = iconForClass(classes[i])
      if (seen.indexOf(ic) < 0) seen.push(ic)
    }
    return seen.join(" ")
  }

  function parseStatusJson(text) {
    var parsed
    try {
      parsed = JSON.parse(String(text || ""))
    } catch (e) {
      return
    }
    if (!parsed || typeof parsed !== "object") return

    var active = safeName(parsed.restored)
    root.layoutName = active
    root.watcherRunning = Boolean(parsed.watcher_running)
    root.restoreActive = Boolean(parsed.restore_active)
    root.sessionEnding = Boolean(parsed.session_ending)
    root.hasPrevious = Boolean(parsed.has_previous)
    root.monitorProfile = safeName(parsed.monitor_profile)
    if (typeof parsed.version === "string" && parsed.version.length > 0)
      root.currentVersion = plain(parsed.version).slice(0, 24)
    if (parsed.update && typeof parsed.update === "object") {
      root.applyUpdateJson(parsed.update)
    }

    var items = Array.isArray(parsed.layouts) ? parsed.layouts : []
    var activeWin = -1
    var foundAuto = false
    var autoWin = 0
    var autoTime = ""
    var saved = 0
    var backups = 0
    var skipped = false
    var prevWin = 0
    var prevTime = ""
    var savedRows = []
    var autoRows = []
    var backupRows = []

    for (var i = 0; i < items.length && i < 64; i++) {
      var it = items[i]
      if (!it || typeof it !== "object") continue
      var name = safeName(it.name)
      if (!name) continue
      var count = Math.max(0, Math.min(9999, Math.floor(Number(it.windows) || 0)))
      var wsCount = Math.max(0, Math.min(99, Math.floor(Number(it.workspaces) || 0)))
      var icons = iconStripForClasses(it.classes)
      var kind = String(it.kind || "saved")
      if (kind !== "saved" && kind !== "auto" && kind !== "backup" && kind !== "skipped" && kind !== "previous" && kind !== "profile")
        kind = "saved"
      var when = String(it.saved_local || "").slice(0, 32)
      var row = { name: name, kind: kind, windows: count, workspaces: wsCount, icons: icons, savedLocal: when }

      if (active !== "" && name === active) activeWin = count
      if (kind === "auto") {
        foundAuto = true
        autoWin = count
        autoTime = when
        autoRows.push(row)
      } else if (kind === "backup") {
        backups++
        backupRows.push(row)
      } else if (kind === "skipped") {
        skipped = true
      } else if (kind === "previous") {
        prevWin = count
        prevTime = when
      } else if (kind === "profile") {
        // Shown via monitor-profile badge; omit from primary saved list.
      } else {
        saved++
        savedRows.push(row)
      }
    }

    root.activeWindows = activeWin
    root.hasAutosave = foundAuto
    root.autosaveWindows = autoWin
    root.autosaveTime = autoTime
    root.savedCount = saved
    root.backupCount = backups
    root.hasSkipped = skipped
    root.previousWindows = prevWin
    root.previousTime = prevTime
    // Keep user-saved layouts first and ALWAYS include `last` (`autoRows`) so
    // having 12+ named layouts never pushes `last` out of the popup.
    root.layoutEntries = savedRows.slice(0, 40).concat(autoRows)
    root.backupEntries = backupRows.slice(0, 6)
  }

  function statusLabel() {
    if (root.restoreActive) return strings.t("status.restoring")
    if (root.sessionEnding) return strings.t("status.ending")
    if (root.watcherRunning) return strings.t("status.watching")
    return strings.t("status.stopped")
  }

  function buildTooltip() {
    var lines = []
    if (root.layoutName !== "") {
      if (root.activeWindows >= 0) {
        lines.push(strings.t("active.label").arg(root.layoutName).arg(formatWindows(root.activeWindows)))
      } else {
        lines.push(strings.t("active.labelNoCount").arg(root.layoutName))
      }
    } else {
      lines.push(strings.t("title") + " · " + strings.t("active.none"))
    }

    if (root.hasAutosave) {
      lines.push(strings.t("autosave.label").arg(formatWindows(root.autosaveWindows)).arg(formatSavedTime(root.autosaveTime)))
    } else if (root.savedCount === 0 && root.backupCount === 0) {
      lines.push(strings.t("autosave.none"))
    }

    var counts = []
    if (root.savedCount > 0) counts.push(strings.t("counts.saved").arg(formatNumber(root.savedCount)))
    if (root.backupCount > 0) counts.push(strings.tn("counts.backup", root.backupCount).arg(formatNumber(root.backupCount)))
    if (root.hasSkipped) counts.push(strings.t("counts.skipped"))
    counts.push(statusLabel())
    lines.push(counts.join(" · "))

    if (root.updateAvailable && root.latestVersion !== "") {
      lines.push(strings.t("tooltip.updateAvailable").arg(root.latestVersion))
    }

    lines.push(root.clickBehavior === "menu" ? strings.t("tooltip.actionsMenu") : strings.t("tooltip.actions"))
    return plain(lines.join("\n"))
  }

  function shellQuote(arg) {
    return "'" + String(arg).replace(/'/g, "'\\''") + "'"
  }

  function runRestore(name) {
    var valid = safeName(name)
    if (!valid || !root.bar) return
    root.popupOpen = false
    // Route through `encore-menu restore <name>` for desktop notifications and
    // unified restore.log output, falling back to `encore restore`.
    root.bar.run("if command -v " + shellQuote(root.menuCommand) + " >/dev/null; then "
      + shellQuote(root.menuCommand) + " restore " + valid
      + "; else " + shellQuote(root.encoreCommand) + " restore " + valid + "; fi")
    refreshTimer.restart()
  }

  function runSwitch(name) {
    var valid = safeName(name)
    if (!valid || !root.bar) return
    root.popupOpen = false
    root.bar.run("if command -v " + shellQuote(root.menuCommand) + " >/dev/null; then "
      + shellQuote(root.menuCommand) + " switch " + valid
      + "; else " + shellQuote(root.encoreCommand) + " switch " + valid + "; fi")
    refreshTimer.restart()
  }

  function dismissPrevious() {
    if (!root.bar) return
    root.hasPrevious = false
    root.previousWindows = 0
    root.previousTime = ""
    root.bar.run(shellQuote(root.encoreCommand) + " delete previous")
    refreshTimer.restart()
  }

  function applyUpdateJson(obj) {
    if (!obj || typeof obj !== "object") return
    if (typeof obj.current === "string" && obj.current.length > 0)
      root.currentVersion = plain(obj.current).slice(0, 24)
    if (typeof obj.latest === "string" && obj.latest.length > 0)
      root.latestVersion = plain(obj.latest).slice(0, 24)
    root.updateAvailable = Boolean(obj.update_available)
  }

  function parseUpdateText(text) {
    root.updateChecking = false
    try {
      var parsed = JSON.parse(String(text || ""))
      root.applyUpdateJson(parsed)
    } catch (e) {}
  }

  function checkUpdate(force) {
    if (updateProc.running) return
    root.updateChecking = true
    updateProc.command = force
      ? [root.encoreCommand, "check-update", "--force", "--json"]
      : [root.encoreCommand, "check-update", "--json"]
    updateProc.running = true
  }

  function runAgent() {
    if (!root.bar) return
    root.popupOpen = false
    root.bar.run(shellQuote(root.encoreCommand) + " agent")
  }

  function runSelfUpdate() {
    if (!root.bar) return
    root.popupOpen = false
    var cmd = shellQuote(root.encoreCommand) + " update; echo; read -n1 -r -p 'Press any key to close…'"
    root.bar.run("if command -v omarchy-launch-floating-terminal-with-presentation >/dev/null; then "
      + "omarchy-launch-floating-terminal-with-presentation " + shellQuote("bash -lc " + shellQuote(cmd))
      + "; else xdg-terminal-exec bash -lc " + shellQuote(cmd) + "; fi")
  }

  function refresh() {
    if (!statusProc.running) statusProc.running = true
  }

  Process {
    id: statusProc
    command: [root.encoreCommand, "status", "--json"]
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: root.parseStatusJson(text)
    }
  }

  Process {
    id: updateProc
    command: [root.encoreCommand, "check-update", "--json"]
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: root.parseUpdateText(text)
    }
  }

  Timer {
    id: refreshTimer
    interval: root.refreshSeconds * 1000
    running: true
    repeat: true
    triggeredOnStart: true
    onTriggered: root.refresh()
  }

  // Quiet background update check (uses the 6-hour disk cache so it makes at
  // most one GitHub request every 6 hours, lighting a subtle dot on the bar
  // icon only when a newer Encore release is published).
  Timer {
    id: initialUpdateTimer
    interval: 15000
    running: true
    repeat: false
    onTriggered: root.checkUpdate(false)
  }

  Timer {
    id: periodicUpdateTimer
    interval: 6 * 60 * 60 * 1000
    running: true
    repeat: true
    onTriggered: root.checkUpdate(false)
  }

  implicitWidth: button.implicitWidth
  implicitHeight: button.implicitHeight

  WidgetButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    text: "󰕮"
    fontSize: Style.bar.iconFont
    active: root.hasSkipped || root.restoreActive
    tooltipText: root.buildTooltip()
    onTooltipHoveredChanged: if (tooltipHovered) root.refresh()
    onTooltipTextChanged: if (tooltipHovered && root.bar) root.bar.showTooltip(button, tooltipText)
    onPressed: function(mouseButton) {
      if (!root.bar) return
      if (mouseButton === Qt.RightButton) {
        root.popupOpen = false
        root.bar.run(root.uiCommand)
      } else if (root.clickBehavior === "menu") {
        root.bar.run(root.menuCommand)
      } else {
        root.popupOpen = !root.popupOpen
        if (root.popupOpen) root.refresh()
      }
    }

    Rectangle {
      visible: root.updateAvailable && !root.restoreActive
      width: Style.space(6)
      height: Style.space(6)
      radius: width / 2
      color: Commons.Color.accent
      anchors.top: parent.top
      anchors.right: parent.right
      anchors.topMargin: Style.space(5)
      anchors.rightMargin: Style.space(4)
    }
  }

  PopupCard {
    id: popup
    anchorItem: root
    bar: root.bar
    owner: root
    open: root.popupOpen
    contentWidth: popup.fittedContentWidth(Style.space(320))
    contentHeight: popup.fittedContentHeight(column.implicitHeight)

    Column {
      id: column
      width: parent.width
      spacing: Style.space(8)

      FocusScope {
        id: keyScope
        width: 0
        height: 0
        focus: root.popupOpen
        Keys.onPressed: function(event) {
          var items = root.filteredEntries()
          if (event.key === Qt.Key_Escape) {
            if (root.filtering || root.filterText !== "") {
              root.filterText = ""
              root.filtering = false
              root.clampSelection()
            } else {
              root.popupOpen = false
            }
            event.accepted = true
            return
          }
          if (event.key === Qt.Key_Down || (!root.filtering && event.key === Qt.Key_J)) {
            if (items.length > 0) {
              root.selectedIndex = (root.selectedIndex + 1) % items.length
              listFlick.ensureSelectedVisible()
            }
            event.accepted = true
            return
          }
          if (event.key === Qt.Key_Up || (!root.filtering && event.key === Qt.Key_K)) {
            if (items.length > 0) {
              root.selectedIndex = (root.selectedIndex - 1 + items.length) % items.length
              listFlick.ensureSelectedVisible()
            }
            event.accepted = true
            return
          }
          if (event.key === Qt.Key_Return || event.key === Qt.Key_Enter) {
            if (items.length > 0 && root.selectedIndex >= 0 && root.selectedIndex < items.length) {
              root.runRestore(items[root.selectedIndex].name)
            }
            event.accepted = true
            return
          }
          if (root.filtering) {
            if (event.key === Qt.Key_Backspace) {
              root.filterText = root.filterText.slice(0, -1)
              root.clampSelection()
              event.accepted = true
              return
            }
            if (event.text && event.text.length === 1 && event.text >= " " && event.text !== "\x7f") {
              root.filterText = (root.filterText + event.text).slice(0, 32)
              root.clampSelection()
              event.accepted = true
              return
            }
            return
          }
          if (event.key === Qt.Key_Slash) {
            root.filtering = true
            event.accepted = true
          } else if (event.key === Qt.Key_S) {
            if (items.length > 0 && root.selectedIndex >= 0 && root.selectedIndex < items.length) {
              root.runSwitch(items[root.selectedIndex].name)
            }
            event.accepted = true
          } else if (event.key === Qt.Key_B && root.hasPrevious) {
            root.runSwitch("previous")
            event.accepted = true
          } else if (event.key === Qt.Key_A) {
            root.runAgent()
            event.accepted = true
          }
        }
      }

      // Header: title + live watcher/restore status pill
      Row {
        width: parent.width
        spacing: Style.space(8)

        Text {
          textFormat: Text.PlainText
          text: strings.t("title")
          color: Commons.Color.popups.text
          font.family: Style.font.family
          font.pixelSize: Style.font.subtitle
          font.bold: true
          width: parent.width - statusBadge.implicitWidth - Style.space(8)
          elide: Text.ElideRight
          anchors.verticalCenter: parent.verticalCenter
        }

        Rectangle {
          id: statusBadge
          radius: Style.space(4)
          color: root.restoreActive
            ? Qt.alpha(Commons.Color.accent, 0.22)
            : (root.watcherRunning ? Qt.alpha(Commons.Color.popups.text, 0.1) : Qt.alpha(Commons.Color.urgent, 0.18))
          implicitWidth: statusText.implicitWidth + Style.space(12)
          implicitHeight: statusText.implicitHeight + Style.space(4)
          anchors.verticalCenter: parent.verticalCenter

          Text {
            id: statusText
            anchors.centerIn: parent
            textFormat: Text.PlainText
            text: root.statusLabel()
            color: root.restoreActive
              ? Commons.Color.accent
              : (root.watcherRunning ? Commons.Color.popups.text : Commons.Color.urgent)
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
          }
        }
      }

      // Active & autosave summary
      Column {
        width: parent.width
        spacing: Style.space(2)

        Text {
          width: parent.width
          textFormat: Text.PlainText
          text: root.layoutName !== ""
            ? (root.activeWindows >= 0
                ? strings.t("active.label").arg(root.layoutName).arg(root.formatWindows(root.activeWindows))
                : strings.t("active.labelNoCount").arg(root.layoutName))
            : strings.t("active.none")
          color: Commons.Color.popups.text
          font.family: Style.font.family
          font.pixelSize: Style.font.body
          elide: Text.ElideRight
        }

        Text {
          width: parent.width
          textFormat: Text.PlainText
          visible: root.hasAutosave || (root.savedCount === 0 && root.backupCount === 0)
          text: root.hasAutosave
            ? strings.t("autosave.label").arg(root.formatWindows(root.autosaveWindows)).arg(root.formatSavedTime(root.autosaveTime))
            : strings.t("autosave.none")
          color: Qt.alpha(Commons.Color.popups.text, 0.72)
          font.family: Style.font.family
          font.pixelSize: Style.font.caption
          elide: Text.ElideRight
        }

        Text {
          width: parent.width
          textFormat: Text.PlainText
          visible: root.monitorProfile !== ""
          text: "󰍹 " + root.monitorProfile.replace(/_/g, " + ")
          color: Qt.alpha(Commons.Color.popups.text, 0.56)
          font.family: Style.font.family
          font.pixelSize: Style.font.caption
          elide: Text.ElideRight
        }
      }

      // 1-click switch-back pill when `previous` (snapshot before last `switch`) exists
      Rectangle {
        visible: root.hasPrevious
        width: parent.width
        radius: Style.space(6)
        color: prevHover.containsMouse
          ? Qt.alpha(Commons.Color.accent, 0.24)
          : Qt.alpha(Commons.Color.accent, 0.12)
        border.width: 1
        border.color: Qt.alpha(Commons.Color.accent, 0.35)
        implicitHeight: prevContent.implicitHeight + Style.space(12)

        Behavior on color {
          ColorAnimation { duration: root.hoverDuration; easing.type: Easing.OutCubic }
        }

        MouseArea {
          id: prevHover
          anchors.fill: parent
          hoverEnabled: true
          cursorShape: Qt.PointingHandCursor
          onClicked: root.runSwitch("previous")
        }

        Row {
          id: prevContent
          anchors {
            left: parent.left
            right: parent.right
            verticalCenter: parent.verticalCenter
            leftMargin: Style.space(10)
            rightMargin: Style.space(8)
          }
          spacing: Style.space(8)

          Text {
            id: prevIcon
            textFormat: Text.PlainText
            text: "󰕌"
            color: Commons.Color.accent
            font.family: Style.font.family
            font.pixelSize: Style.font.body
            anchors.verticalCenter: parent.verticalCenter
          }

          Column {
            width: parent.width - prevIcon.implicitWidth - prevDismiss.width - Style.space(16)
            spacing: Style.space(1)
            anchors.verticalCenter: parent.verticalCenter

            Text {
              width: parent.width
              textFormat: Text.PlainText
              text: strings.t("action.switchBack")
              color: Commons.Color.popups.text
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              font.bold: true
              elide: Text.ElideRight
            }

            Text {
              width: parent.width
              visible: root.previousWindows > 0 || root.previousTime !== ""
              textFormat: Text.PlainText
              text: root.previousTime !== ""
                ? strings.t("previous.meta").arg(root.formatWindows(root.previousWindows)).arg(root.formatSavedTime(root.previousTime))
                : root.formatWindows(root.previousWindows)
              color: Qt.alpha(Commons.Color.popups.text, 0.68)
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              elide: Text.ElideRight
            }
          }

          Rectangle {
            id: prevDismiss
            width: Style.space(22)
            height: Style.space(22)
            radius: Style.space(4)
            anchors.verticalCenter: parent.verticalCenter
            color: prevDismissHover.containsMouse
              ? Qt.alpha(Commons.Color.popups.text, 0.16)
              : "transparent"

            Text {
              anchors.centerIn: parent
              textFormat: Text.PlainText
              text: "×"
              color: Qt.alpha(Commons.Color.popups.text, prevDismissHover.containsMouse ? 1.0 : 0.65)
              font.family: Style.font.family
              font.pixelSize: Style.font.body
            }

            MouseArea {
              id: prevDismissHover
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: function(mouse) {
                mouse.accepted = true
                root.dismissPrevious()
              }
            }
          }
        }
      }

      // Crash-recovery banner when `last-skipped` exists
      Rectangle {
        visible: root.hasSkipped
        width: parent.width
        radius: Style.space(6)
        color: Qt.alpha(Commons.Color.urgent, 0.16)
        border.color: Qt.alpha(Commons.Color.urgent, 0.45)
        border.width: 1
        implicitHeight: skippedCol.implicitHeight + Style.space(12)

        Column {
          id: skippedCol
          anchors {
            left: parent.left
            right: parent.right
            verticalCenter: parent.verticalCenter
            margins: Style.space(8)
          }
          spacing: Style.space(4)

          Text {
            width: parent.width
            textFormat: Text.PlainText
            text: strings.t("skipped.banner")
            color: Commons.Color.popups.text
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
            wrapMode: Text.WordWrap
          }

          Rectangle {
            radius: Style.space(4)
            color: skippedHover.containsMouse ? Qt.alpha(Commons.Color.urgent, 0.35) : Qt.alpha(Commons.Color.urgent, 0.22)
            implicitWidth: skippedBtnText.implicitWidth + Style.space(12)
            implicitHeight: skippedBtnText.implicitHeight + Style.space(6)

            Text {
              id: skippedBtnText
              anchors.centerIn: parent
              textFormat: Text.PlainText
              text: strings.t("skipped.restore")
              color: Commons.Color.popups.text
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              font.bold: true
            }

            MouseArea {
              id: skippedHover
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: root.runRestore("last-skipped")
            }
          }
        }
      }

      // Divider
      Rectangle {
        visible: root.layoutEntries.length > 0
        width: parent.width
        height: 1
        color: Qt.alpha(Commons.Color.popups.text, 0.14)
      }

      // Inline keyboard filter bar (triggered via `/`)
      Rectangle {
        visible: root.filtering || root.filterText !== ""
        width: parent.width
        radius: Style.space(5)
        color: Qt.alpha(Commons.Color.accent, 0.12)
        border.width: 1
        border.color: Qt.alpha(Commons.Color.accent, 0.45)
        implicitHeight: filterRowText.implicitHeight + Style.space(8)

        Text {
          id: filterRowText
          anchors {
            left: parent.left
            right: parent.right
            verticalCenter: parent.verticalCenter
            leftMargin: Style.space(8)
            rightMargin: Style.space(8)
          }
          textFormat: Text.PlainText
          text: root.filterText !== "" ? ("/ " + root.plain(root.filterText)) : "/ Type to filter…"
          color: root.filterText !== "" ? Commons.Color.popups.text : Qt.alpha(Commons.Color.popups.text, 0.6)
          font.family: Style.font.family
          font.pixelSize: Style.font.caption
          elide: Text.ElideRight
        }
      }

      // Scrollable quick-switch layout list + collapsible backups so long lists
      // and open banners never push the action buttons or version footer off screen.
      Flickable {
        id: listFlick
        visible: root.layoutEntries.length > 0 || root.backupEntries.length > 0
        width: parent.width
        height: Math.min(listContent.implicitHeight, Style.space(320))
        contentWidth: width
        contentHeight: listContent.implicitHeight
        clip: true
        boundsBehavior: Flickable.StopAtBounds
        interactive: contentHeight > height

        function ensureSelectedVisible() {
          if (contentHeight <= height) return
          var item = layoutRepeater.itemAt(root.selectedIndex)
          if (!item) return
          var top = item.y
          var bottom = item.y + item.height
          if (top < contentY) contentY = top
          else if (bottom > contentY + height) contentY = Math.min(contentHeight - height, bottom - height)
        }

        Column {
          id: listContent
          width: listFlick.width
          spacing: Style.space(4)

      // Quick-switch layout list
      Column {
        visible: root.layoutEntries.length > 0
        width: parent.width
        spacing: Style.space(2)

        Text {
          visible: root.filterText !== "" && root.filteredEntries().length === 0
          width: parent.width
          topPadding: Style.space(8)
          bottomPadding: Style.space(8)
          horizontalAlignment: Text.AlignHCenter
          textFormat: Text.PlainText
          text: strings.t("filter.empty")
          color: Qt.alpha(Commons.Color.popups.text, 0.65)
          font.family: Style.font.family
          font.pixelSize: Style.font.caption
        }

        Repeater {
          id: layoutRepeater
          model: root.filteredEntries()

          Rectangle {
            required property var modelData
            required property int index
            readonly property bool isActive: modelData.name === root.layoutName
            readonly property bool isSelected: index === root.selectedIndex
            width: parent.width
            radius: Style.space(6)
            color: (rowMouse.containsMouse || isSelected)
              ? Qt.alpha(Commons.Color.accent, 0.20)
              : (isActive ? Qt.alpha(Commons.Color.popups.text, 0.08) : "transparent")
            border.width: (isSelected || isActive) ? 1 : 0
            border.color: isSelected
              ? Qt.alpha(Commons.Color.accent, 0.65)
              : Qt.alpha(Commons.Color.accent, 0.35)
            implicitHeight: rowCol.implicitHeight + Style.space(12)

            Behavior on color {
              ColorAnimation { duration: root.hoverDuration; easing.type: Easing.OutCubic }
            }

            Column {
              id: rowCol
              anchors {
                left: parent.left
                right: parent.right
                verticalCenter: parent.verticalCenter
                leftMargin: Style.space(8)
                rightMargin: Style.space(8)
              }
              spacing: Style.space(2)

              Row {
                width: parent.width
                spacing: Style.space(6)

                Text {
                  textFormat: Text.PlainText
                  text: isActive ? "✓" : (modelData.kind === "auto" ? "󰁯" : "󰕮")
                  color: isActive ? Commons.Color.accent : Qt.alpha(Commons.Color.popups.text, 0.72)
                  font.family: Style.font.family
                  font.pixelSize: Style.font.body
                  anchors.verticalCenter: parent.verticalCenter
                }

                Text {
                  textFormat: Text.PlainText
                  text: modelData.name
                  color: Commons.Color.popups.text
                  font.family: Style.font.family
                  font.pixelSize: Style.font.body
                  font.bold: isActive
                  width: parent.width - metaText.implicitWidth - Style.space(24)
                  elide: Text.ElideRight
                  anchors.verticalCenter: parent.verticalCenter
                }

                Text {
                  id: metaText
                  textFormat: Text.PlainText
                  text: root.formatNumber(modelData.windows) + "w · " + root.formatSavedTime(modelData.savedLocal)
                  color: Qt.alpha(Commons.Color.popups.text, 0.65)
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption
                  anchors.verticalCenter: parent.verticalCenter
                }
              }

              Row {
                visible: modelData.icons !== "" || modelData.workspaces > 0
                width: parent.width
                leftPadding: Style.space(18)
                spacing: Style.space(8)

                Text {
                  textFormat: Text.PlainText
                  text: modelData.icons
                  color: Qt.alpha(Commons.Color.popups.text, 0.72)
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption
                  visible: modelData.icons !== ""
                }

                Text {
                  textFormat: Text.PlainText
                  text: modelData.workspaces > 0 ? (root.formatNumber(modelData.workspaces) + " ws") : ""
                  color: Qt.alpha(Commons.Color.popups.text, 0.5)
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption
                  visible: modelData.workspaces > 0
                }
              }
            }

            MouseArea {
              id: rowMouse
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: root.runRestore(modelData.name)
            }

            // Inline 1-click context-switch pill on the right
            Rectangle {
              id: switchBtn
              anchors {
                right: parent.right
                bottom: parent.bottom
                rightMargin: Style.space(6)
                bottomMargin: Style.space(4)
              }
              radius: Style.space(4)
              color: switchMouse.containsMouse
                ? Qt.alpha(Commons.Color.accent, 0.35)
                : Qt.alpha(Commons.Color.popups.text, 0.08)
              implicitWidth: switchLbl.implicitWidth + Style.space(10)
              implicitHeight: switchLbl.implicitHeight + Style.space(4)

              Behavior on color {
                ColorAnimation { duration: root.hoverDuration; easing.type: Easing.OutCubic }
              }

              Text {
                id: switchLbl
                anchors.centerIn: parent
                textFormat: Text.PlainText
                text: "󰯍 " + strings.t("action.switch")
                color: switchMouse.containsMouse ? Commons.Color.accent : Qt.alpha(Commons.Color.popups.text, 0.78)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
              }

              MouseArea {
                id: switchMouse
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: root.runSwitch(modelData.name)
              }
            }
          }
        }
      }

      // Collapsible backups (`last-1..3`) for 1-click rollback
      Column {
        visible: root.backupEntries.length > 0
        width: parent.width
        spacing: Style.space(2)

        Rectangle {
          width: parent.width
          radius: Style.space(4)
          color: backupToggleMouse.containsMouse ? Qt.alpha(Commons.Color.popups.text, 0.08) : "transparent"
          implicitHeight: backupToggleText.implicitHeight + Style.space(6)

          Text {
            id: backupToggleText
            anchors {
              left: parent.left
              right: parent.right
              verticalCenter: parent.verticalCenter
              leftMargin: Style.space(8)
              rightMargin: Style.space(8)
            }
            textFormat: Text.PlainText
            text: (root.showBackups ? "▾ " : "▸ ") + strings.tn("section.backups", root.backupEntries.length).arg(root.formatNumber(root.backupEntries.length))
            color: Qt.alpha(Commons.Color.popups.text, 0.72)
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
          }

          MouseArea {
            id: backupToggleMouse
            anchors.fill: parent
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            onClicked: root.showBackups = !root.showBackups
          }
        }

        Repeater {
          model: root.showBackups ? root.backupEntries : []

          Rectangle {
            required property var modelData
            width: parent.width
            radius: Style.space(5)
            color: bRowMouse.containsMouse ? Qt.alpha(Commons.Color.accent, 0.18) : "transparent"
            implicitHeight: bRowContent.implicitHeight + Style.space(8)

            Row {
              id: bRowContent
              anchors {
                left: parent.left
                right: parent.right
                verticalCenter: parent.verticalCenter
                leftMargin: Style.space(12)
                rightMargin: Style.space(8)
              }
              spacing: Style.space(6)

              Text {
                textFormat: Text.PlainText
                text: "󰋚"
                color: Qt.alpha(Commons.Color.popups.text, 0.65)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                anchors.verticalCenter: parent.verticalCenter
              }

              Text {
                textFormat: Text.PlainText
                text: modelData.name
                color: Qt.alpha(Commons.Color.popups.text, 0.85)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                width: parent.width - bMetaText.implicitWidth - Style.space(22)
                elide: Text.ElideRight
                anchors.verticalCenter: parent.verticalCenter
              }

              Text {
                id: bMetaText
                textFormat: Text.PlainText
                text: root.formatNumber(modelData.windows) + "w · " + root.formatSavedTime(modelData.savedLocal)
                color: Qt.alpha(Commons.Color.popups.text, 0.6)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                anchors.verticalCenter: parent.verticalCenter
              }
            }

            MouseArea {
              id: bRowMouse
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: root.runRestore(modelData.name)
            }
          }
        }
      }
        }
      }

      // Footer divider
      Rectangle {
        width: parent.width
        height: 1
        color: Qt.alpha(Commons.Color.popups.text, 0.14)
      }

      // Action buttons (Save, Agent, Open Encore)
      Row {
        width: parent.width
        spacing: Style.space(6)

        Repeater {
          model: [
            { label: strings.t("action.save"), action: "save", accent: false },
            { label: strings.t("action.agent"), action: "agent", accent: true },
            { label: strings.t("action.openUi"), action: "ui", accent: false }
          ]

          Rectangle {
            required property var modelData
            width: (parent.width - Style.space(12)) / 3
            radius: Style.space(6)
            color: actionMouse.containsMouse
              ? Qt.alpha(Commons.Color.accent, 0.26)
              : (modelData.accent ? Qt.alpha(Commons.Color.accent, 0.14) : Qt.alpha(Commons.Color.popups.text, 0.08))
            border.width: 1
            border.color: actionMouse.containsMouse
              ? Qt.alpha(Commons.Color.accent, 0.55)
              : (modelData.accent ? Qt.alpha(Commons.Color.accent, 0.35) : Qt.alpha(Commons.Color.popups.text, 0.12))
            implicitHeight: actionText.implicitHeight + Style.space(10)

            Behavior on color {
              ColorAnimation { duration: root.hoverDuration; easing.type: Easing.OutCubic }
            }

            Text {
              id: actionText
              anchors.centerIn: parent
              textFormat: Text.PlainText
              text: modelData.label
              color: modelData.accent ? Commons.Color.accent : Commons.Color.popups.text
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              font.bold: true
            }

            MouseArea {
              id: actionMouse
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: {
                if (modelData.action === "agent") {
                  root.runAgent()
                  return
                }
                root.popupOpen = false
                if (!root.bar) return
                if (modelData.action === "save") root.bar.run(root.menuCommand + " save")
                else root.bar.run(root.uiCommand)
              }
            }
          }
        }
      }

      // Keyboard shortcut legend with bordered keycap pills
      Flow {
        width: parent.width
        spacing: Style.space(6)

        Repeater {
          model: root.hasPrevious
            ? [
                { k: "↑↓", l: "nav" },
                { k: "↵", l: "restore" },
                { k: "s", l: "switch" },
                { k: "b", l: "prev" },
                { k: "a", l: "agent" },
                { k: "/", l: "filter" }
              ]
            : [
                { k: "↑↓", l: "nav" },
                { k: "↵", l: "restore" },
                { k: "s", l: "switch" },
                { k: "a", l: "agent" },
                { k: "/", l: "filter" }
              ]

          Row {
            required property var modelData
            spacing: Style.space(3)

            Rectangle {
              radius: Style.space(3)
              color: Qt.alpha(Commons.Color.popups.text, 0.08)
              border.width: 1
              border.color: Qt.alpha(Commons.Color.popups.text, 0.22)
              implicitWidth: keyLabel.implicitWidth + Style.space(6)
              implicitHeight: keyLabel.implicitHeight + Style.space(2)
              anchors.verticalCenter: parent.verticalCenter

              Text {
                id: keyLabel
                anchors.centerIn: parent
                textFormat: Text.PlainText
                text: modelData.k
                color: Qt.alpha(Commons.Color.popups.text, 0.88)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
              }
            }

            Text {
              textFormat: Text.PlainText
              text: modelData.l
              color: Qt.alpha(Commons.Color.popups.text, 0.50)
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              anchors.verticalCenter: parent.verticalCenter
            }
          }
        }
      }

      // Version & update status footer (ScreenLens-style)
      Rectangle {
        width: parent.width
        radius: Style.space(5)
        color: root.updateAvailable
          ? (updMouse.containsMouse ? Qt.alpha(Commons.Color.accent, 0.28) : Qt.alpha(Commons.Color.accent, 0.16))
          : (updMouse.containsMouse ? Qt.alpha(Commons.Color.popups.text, 0.08) : "transparent")
        border.width: root.updateAvailable ? 1 : 0
        border.color: Qt.alpha(Commons.Color.accent, 0.45)
        implicitHeight: updRow.implicitHeight + Style.space(6)

        Row {
          id: updRow
          anchors {
            left: parent.left
            right: parent.right
            verticalCenter: parent.verticalCenter
            leftMargin: Style.space(6)
            rightMargin: Style.space(6)
          }
          spacing: Style.space(6)

          Text {
            textFormat: Text.PlainText
            text: root.currentVersion !== "" ? ("Encore v" + root.currentVersion) : "Encore"
            color: Qt.alpha(Commons.Color.popups.text, 0.55)
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
            width: parent.width - updStatusText.implicitWidth - Style.space(6)
            elide: Text.ElideRight
            anchors.verticalCenter: parent.verticalCenter
          }

          Text {
            id: updStatusText
            textFormat: Text.PlainText
            text: root.updateChecking
              ? strings.t("update.checking")
              : (root.updateAvailable && root.latestVersion !== ""
                  ? strings.t("update.available").arg(root.latestVersion)
                  : strings.t("update.upToDate"))
            color: root.updateAvailable
              ? Commons.Color.accent
              : Qt.alpha(Commons.Color.popups.text, 0.50)
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
            font.bold: root.updateAvailable
            anchors.verticalCenter: parent.verticalCenter
          }
        }

        MouseArea {
          id: updMouse
          anchors.fill: parent
          hoverEnabled: true
          cursorShape: Qt.PointingHandCursor
          onClicked: {
            if (root.updateAvailable) root.runSelfUpdate()
            else root.checkUpdate(true)
          }
        }
      }
    }
  }
}
