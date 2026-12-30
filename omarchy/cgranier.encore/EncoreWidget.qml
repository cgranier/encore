import QtQuick
import QtQuick.Controls as QQC
import Quickshell.Io
import qs.Commons
import qs.Commons as Commons
import qs.Ui
import qs.Ui as Ui

// Encore on the bar: 3-tile Encore mark icon with subtle state indicators.
// Hover shows active layout, autosave, watcher status, and layout counts.
// Left-click opens a quick session switcher PopupCard (or runs encore-menu if
// clickBehavior is "menu"); right-click opens encore-ui.
BarWidget {
  id: root
  moduleName: "cgranier.encore"

  readonly property string encoreCommand: String(setting("encoreCommand", "encore"))
  readonly property string menuCommand: String(setting("menuCommand", "encore-menu"))
  readonly property string uiCommand: String(setting("uiCommand", "encore-ui"))
  readonly property string clickBehavior: String(setting("clickBehavior", "popup"))
  property int coloredIconOverride: -1 // -1: follow bar setting, 0: mono, 1: colored
  readonly property bool coloredIcon: coloredIconOverride >= 0
    ? (coloredIconOverride === 1)
    : (setting("coloredIcon", false) === true)
  readonly property int refreshSeconds: Math.max(5, Number(setting("refreshIntervalSec", 15)) || 15)
  readonly property int hoverDuration: typeof Style.duration === "function" ? Style.duration(150) : 150
  readonly property int enterDuration: typeof Style.duration === "function" ? Style.duration(180) : 180
  readonly property int pressDuration: typeof Style.duration === "function" ? Style.duration(90) : 90

  // Theme-adaptive semantic colors (safe across dark & light Omarchy themes).
  readonly property bool isLightPopup: (
    Commons.Color.popups.background.r * 0.299
    + Commons.Color.popups.background.g * 0.587
    + Commons.Color.popups.background.b * 0.114
  ) > 0.55
  readonly property color healthyColor: isLightPopup ? "#15803d" : "#56d39c"
  readonly property color warnColor: typeof Commons.Color.warning !== "undefined"
    ? Commons.Color.warning
    : Commons.Color.urgent
  readonly property color accentFg: (
    Commons.Color.accent.r * 0.299
    + Commons.Color.accent.g * 0.587
    + Commons.Color.accent.b * 0.114
  ) > 0.52 ? "#0d131a" : "#ffffff"

  property bool popupOpen: false
  property string layoutName: ""
  property bool watcherRunning: false
  property bool restoreActive: false
  property bool sessionEnding: false
  property int activeWindows: -1
  property bool hasAutosave: false
  property int autosaveWindows: 0
  property int autosaveWorkspaces: 0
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
  property bool manualUpdateCheck: false

  // Floating inline toast state (overlays cleanly without shifting layout)
  property string toastText: ""
  property bool toastError: false

  // Active sub-panel inside popup: "list" | "switchReview" | "menu" | "help"
  property string activePanel: "list"
  property bool confirmDeletePrevious: false
  property bool deletingPrevious: false

  // Inline switch / backup-restore review state
  property string switchReviewMode: "switch" // "switch" | "restore"
  property string switchReviewTarget: ""
  property string switchReviewLabel: ""
  property bool switchPreviewLoading: false
  property string switchPreviewError: ""
  property var switchPreviewData: null
  property bool switchPreviewExpandedApps: false
  property bool switchSubmitting: false
  property int switchPreviewSeq: 0
  property int activePreviewSeq: 0

  // Bounded lists of `{ name, kind, windows, workspaces, icons, savedLocal }`.
  // `layoutEntries` holds user-saved layouts only; `last` lives in the dedicated
  // Latest autosave row so it is never repeated in multiple places.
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

  function cancelSwitchReview() {
    root.switchPreviewSeq++
    if (switchPreviewProc.running) switchPreviewProc.running = false
    root.switchPreviewLoading = false
    root.switchPreviewError = ""
    root.switchPreviewData = null
    root.switchPreviewExpandedApps = false
    root.switchSubmitting = false
    root.switchReviewMode = "switch"
    root.switchReviewTarget = ""
    root.switchReviewLabel = ""
    if (root.activePanel === "switchReview") root.activePanel = "list"
  }

  onPopupOpenChanged: {
    if (popupOpen) {
      root.filterText = ""
      root.filtering = false
      root.selectedIndex = 0
      root.confirmDeletePrevious = false
      // Preserve activePanel if pre-populated externally (e.g. look-plugin testing),
      // otherwise reset to default list view.
      if (root.activePanel !== "switchReview" || root.switchReviewTarget === "") {
        root.activePanel = "list"
        root.cancelSwitchReview()
      }
      Qt.callLater(function() { keyScope.forceActiveFocus() })
      if (!root.updateCheckedThisOpen) {
        root.updateCheckedThisOpen = true
        root.checkUpdate(false)
      }
    } else {
      root.updateCheckedThisOpen = false
      root.confirmDeletePrevious = false
      root.clearToast()
      root.cancelSwitchReview()
      root.activePanel = "list"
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

  function formatSavedTime(ts, includeTodayLabel) {
    var m = /^(\d{4})-(\d{2})-(\d{2})\s+(\d{2}:\d{2})$/.exec(String(ts || ""))
    if (!m) return plain(ts)
    var now = new Date()
    var pad = function(n) { return n < 10 ? "0" + n : String(n) }
    var today = now.getFullYear() + "-" + pad(now.getMonth() + 1) + "-" + pad(now.getDate())
    if (m[1] + "-" + m[2] + "-" + m[3] === today) {
      return includeTodayLabel ? ("Today, " + m[4]) : m[4]
    }
    var months = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"]
    var mon = months[Math.max(0, Math.min(11, parseInt(m[2], 10) - 1))]
    var day = parseInt(m[3], 10)
    return mon + " " + day + ", " + m[4]
  }

  function formatWindows(n) {
    return strings.tn("window", n).arg(formatNumber(n))
  }

  function formatWorkspaces(n) {
    return strings.tn("workspace", n).arg(formatNumber(n))
  }

  function formatWindowsAndWorkspaces(wins, ws) {
    if (ws > 0) {
      return strings.t("meta.windowsWorkspaces").arg(formatWindows(wins)).arg(formatWorkspaces(ws))
    }
    return formatWindows(wins)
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

  function iconListForClasses(classes) {
    if (!Array.isArray(classes)) return []
    var seen = []
    for (var i = 0; i < classes.length && seen.length < 5; i++) {
      var ic = iconForClass(classes[i])
      if (seen.indexOf(ic) < 0) seen.push(ic)
    }
    return seen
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
    var autoWs = 0
    var autoTime = ""
    var saved = 0
    var backups = 0
    var skipped = false
    var prevWin = 0
    var prevTime = ""
    var savedRows = []
    var backupRows = []

    for (var i = 0; i < items.length && i < 64; i++) {
      var it = items[i]
      if (!it || typeof it !== "object") continue
      var name = safeName(it.name)
      if (!name) continue
      var count = Math.max(0, Math.min(9999, Math.floor(Number(it.windows) || 0)))
      var wsCount = Math.max(0, Math.min(99, Math.floor(Number(it.workspaces) || 0)))
      var icons = iconListForClasses(it.classes)
      var kind = String(it.kind || "saved")
      if (kind !== "saved" && kind !== "auto" && kind !== "backup" && kind !== "skipped" && kind !== "previous" && kind !== "profile")
        kind = "saved"
      var when = String(it.saved_local || "").slice(0, 32)
      var row = { name: name, kind: kind, windows: count, workspaces: wsCount, icons: icons, savedLocal: when }

      if (active !== "" && name === active) activeWin = count
      if (kind === "auto") {
        foundAuto = true
        autoWin = count
        autoWs = wsCount
        autoTime = when
      } else if (kind === "backup") {
        backups++
        backupRows.push(row)
      } else if (kind === "skipped") {
        skipped = true
      } else if (kind === "previous") {
        prevWin = count
        prevTime = when
      } else if (kind === "profile") {
        // Shown via monitor-profile line; omit from saved layouts list.
      } else {
        saved++
        savedRows.push(row)
      }
    }

    root.activeWindows = activeWin
    root.hasAutosave = foundAuto
    root.autosaveWindows = autoWin
    root.autosaveWorkspaces = autoWs
    root.autosaveTime = autoTime
    root.savedCount = saved
    root.backupCount = backups
    root.hasSkipped = skipped
    root.previousWindows = prevWin
    root.previousTime = prevTime
    root.layoutEntries = savedRows.slice(0, 40)
    root.backupEntries = backupRows.slice(0, 6)
    root.clampSelection()
  }

  function statusLabel() {
    if (root.restoreActive) return strings.t("status.restoring")
    if (root.sessionEnding) return strings.t("status.ending")
    if (root.watcherRunning) return strings.t("status.watching")
    return strings.t("status.stopped")
  }

  function statusDotColor() {
    if (root.restoreActive) return Commons.Color.accent
    if (root.sessionEnding || !root.watcherRunning) return root.warnColor
    return root.healthyColor
  }

  function buildTooltip() {
    var lines = []
    if (root.layoutName !== "") {
      var displayActive = root.layoutName === "last" ? strings.t("autosave.title") : root.layoutName
      if (root.activeWindows >= 0) {
        lines.push(strings.t("active.label").arg(displayActive).arg(formatWindows(root.activeWindows)))
      } else {
        lines.push(strings.t("active.labelNoCount").arg(displayActive))
      }
    } else {
      lines.push(strings.t("title") + " · " + strings.t("active.none"))
    }

    if (root.hasAutosave) {
      lines.push(strings.t("autosave.tooltip").arg(formatWindows(root.autosaveWindows)).arg(formatSavedTime(root.autosaveTime, false)))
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
    root.bar.run("if command -v " + shellQuote(root.menuCommand) + " >/dev/null; then "
      + shellQuote(root.menuCommand) + " restore " + valid
      + "; else " + shellQuote(root.encoreCommand) + " restore " + valid + "; fi")
    refreshTimer.restart()
  }

  function runSwitch(name) {
    var valid = safeName(name)
    if (!valid || !root.bar || root.switchSubmitting) return
    root.switchSubmitting = true
    root.popupOpen = false
    root.bar.run("if command -v " + shellQuote(root.menuCommand) + " >/dev/null; then "
      + shellQuote(root.menuCommand) + " switch " + valid
      + "; else " + shellQuote(root.encoreCommand) + " switch " + valid + "; fi")
    refreshTimer.restart()
  }

  function requestSwitchPreview(name) {
    var valid = safeName(name)
    if (!valid) return
    root.switchPreviewSeq++
    var seq = root.switchPreviewSeq
    root.activePreviewSeq = seq
    root.switchReviewMode = "switch"
    root.switchReviewTarget = valid
    root.switchReviewLabel = valid
    root.switchPreviewLoading = true
    root.switchPreviewError = ""
    root.switchPreviewData = null
    root.switchPreviewExpandedApps = false
    root.switchSubmitting = false
    root.activePanel = "switchReview"

    if (switchPreviewProc.running) switchPreviewProc.running = false
    switchPreviewProc.command = [root.encoreCommand, "switch", valid, "--dry-run", "--json"]
    switchPreviewProc.running = true
  }

  function requestRestorePreview(name, displayLabel) {
    var valid = safeName(name)
    if (!valid) return
    root.switchPreviewSeq++
    var seq = root.switchPreviewSeq
    root.activePreviewSeq = seq
    root.switchReviewMode = "restore"
    root.switchReviewTarget = valid
    root.switchReviewLabel = displayLabel ? plain(displayLabel) : valid
    root.switchPreviewLoading = true
    root.switchPreviewError = ""
    root.switchPreviewData = null
    root.switchPreviewExpandedApps = false
    root.switchSubmitting = false
    root.activePanel = "switchReview"

    if (switchPreviewProc.running) switchPreviewProc.running = false
    switchPreviewProc.command = [root.encoreCommand, "restore", valid, "--missing", "--dry-run", "--json"]
    switchPreviewProc.running = true
  }

  function handleSwitchPreviewOutput(seq, text, exitCode) {
    // Discard stale/late results if the user switched targets, canceled, or closed popup.
    if (!root.popupOpen || root.activePanel !== "switchReview" || seq !== root.activePreviewSeq)
      return

    var errMsg = root.switchReviewMode === "restore" ? strings.t("review.errorRestore") : strings.t("review.error")
    root.switchPreviewLoading = false
    if (exitCode !== 0) {
      root.switchPreviewError = errMsg
      return
    }

    var parsed
    try {
      parsed = JSON.parse(String(text || ""))
    } catch (e) {
      root.switchPreviewError = errMsg
      return
    }
    if (!parsed || typeof parsed !== "object") {
      root.switchPreviewError = errMsg
      return
    }

    if (root.switchReviewMode === "restore") {
      var sum = parsed.summary
      if (!sum || typeof sum !== "object"
          || typeof sum.mapped_windows !== "number"
          || typeof sum.requested_launches !== "number") {
        root.switchPreviewError = errMsg
        return
      }
      root.switchPreviewData = {
        keep: Math.max(0, Math.floor(sum.mapped_windows)),
        open: Math.max(0, Math.floor(sum.requested_launches)),
        close: 0,
        closingApps: [],
        busyCount: 0,
        busyItems: []
      }
      return
    }

    if (!parsed.switch_preview || typeof parsed.switch_preview !== "object") {
      root.switchPreviewError = errMsg
      return
    }

    var sp = parsed.switch_preview
    if (typeof sp.keep_count !== "number"
        || typeof sp.launch_count !== "number"
        || typeof sp.close_count !== "number"
        || typeof sp.busy_count !== "number") {
      root.switchPreviewError = errMsg
      return
    }

    var apps = []
    if (Array.isArray(sp.closing_apps)) {
      for (var i = 0; i < sp.closing_apps.length && i < 32; i++) {
        var a = String(sp.closing_apps[i] || "").trim().slice(0, 48)
        if (a !== "") apps.push(a)
      }
    }
    var busyItems = []
    if (Array.isArray(sp.busy_items)) {
      for (var j = 0; j < sp.busy_items.length && j < 16; j++) {
        var b = sp.busy_items[j]
        if (b && typeof b === "object") {
          busyItems.push({
            kind: String(b.kind || "").slice(0, 32),
            program: String(b.program || "").slice(0, 32),
            source: String(b.source || "").slice(0, 64)
          })
        }
      }
    }

    var closeCount = Math.max(0, Math.floor(sp.close_count))
    var busyCount = Math.max(busyItems.length, Math.floor(sp.busy_count))
    root.switchPreviewData = {
      keep: Math.max(0, Math.floor(sp.keep_count)),
      open: Math.max(0, Math.floor(sp.launch_count)),
      close: closeCount,
      closingApps: apps,
      busyCount: busyCount,
      busyItems: busyItems
    }

    // Direct switch ONLY when the plan reliably establishes zero closures and zero busy tasks.
    if (closeCount === 0 && busyCount === 0) {
      root.runSwitch(root.switchReviewTarget)
    }
  }

  function runOpenEmptyWs(name) {
    var valid = safeName(name)
    if (!valid || !root.bar) return
    root.popupOpen = false
    root.bar.run(shellQuote(root.encoreCommand) + " restore " + valid + " --ws empty")
    refreshTimer.restart()
  }

  function executeDeletePrevious() {
    if (deletePrevProc.running) return
    root.deletingPrevious = true
    deletePrevProc.command = [root.encoreCommand, "delete", "previous"]
    deletePrevProc.running = true
  }

  function showToast(msg, isError) {
    root.toastText = plain(msg)
    root.toastError = Boolean(isError)
    toastClearTimer.restart()
  }

  function clearToast() {
    toastClearTimer.stop()
    root.toastText = ""
    root.toastError = false
  }

  function toggleColoredIcon() {
    var next = !root.coloredIcon
    root.coloredIconOverride = next ? 1 : 0
    if (root.bar) {
      root.bar.run("omarchy bar set cgranier.encore coloredIcon " + (next ? "true" : "false") + " --json")
    }
    root.showToast(next ? strings.t("toast.iconColored") : strings.t("toast.iconMono"), false)
  }

  function openUi(args) {
    if (!root.bar) return
    root.popupOpen = false
    root.bar.run(args ? (shellQuote(root.uiCommand) + " " + args) : shellQuote(root.uiCommand))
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
    var wasManual = root.manualUpdateCheck
    root.manualUpdateCheck = false
    root.updateChecking = false
    try {
      var parsed = JSON.parse(String(text || ""))
      root.applyUpdateJson(parsed)
      if (wasManual && root.popupOpen) {
        if (root.updateAvailable && root.latestVersion !== "") {
          root.showToast(strings.t("toast.updateAvailable").arg(root.latestVersion), false)
        } else if (root.currentVersion !== "") {
          root.showToast(strings.t("toast.upToDate").arg(root.currentVersion), false)
        }
      }
    } catch (e) {}
  }

  function checkUpdate(force) {
    if (updateProc.running) return
    root.updateChecking = true
    root.manualUpdateCheck = Boolean(force)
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

  Process {
    id: switchPreviewProc
    property string collectedOut: ""
    property int reqSeq: 0
    onRunningChanged: {
      if (running) {
        collectedOut = ""
        reqSeq = root.activePreviewSeq
      }
    }
    stdout: StdioCollector {
      waitForEnd: true
      onStreamFinished: switchPreviewProc.collectedOut = text
    }
    onExited: function(exitCode) {
      root.handleSwitchPreviewOutput(switchPreviewProc.reqSeq, switchPreviewProc.collectedOut, exitCode)
    }
  }

  // Keyboard-summonable IPC: `omarchy-shell encore toggle|open|close`
  ShellIpc {
    enabled: true
    target: "encore"

    function open(): void {
      root.popupOpen = true
      root.refresh()
    }
    function close(): void {
      root.popupOpen = false
    }
    function toggle(): void {
      root.popupOpen = !root.popupOpen
      if (root.popupOpen) root.refresh()
    }
  }

  Timer {
    id: toastClearTimer
    interval: 3200
    repeat: false
    onTriggered: root.clearToast()
  }

  Process {
    id: deletePrevProc
    onExited: function(exitCode) {
      root.deletingPrevious = false
      root.confirmDeletePrevious = false
      if (exitCode === 0) {
        root.activePanel = "list"
        root.showToast(strings.t("toast.previousDeleted"), false)
      } else {
        root.showToast(strings.t("toast.previousDeleteFailed"), true)
      }
      root.refresh()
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
    text: "\u2003"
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

    // 3-tile Encore dwindle logo: monochrome bar text by default to blend with
    // Omarchy's top bar, or two-tone brand colors when `coloredIcon` is enabled.
    Item {
      id: barBrandMark
      readonly property int sz: Math.max(14, Math.round(Style.bar.iconFont * 1.0))
      readonly property int gap: 2
      readonly property int lw: Math.round(sz * 0.50)
      readonly property int th: Math.round(sz * 0.50)
      readonly property real rad: 1.5
      readonly property color monoColor: (Commons.Color.bar && Commons.Color.bar.text)
        ? Commons.Color.bar.text
        : Commons.Color.popups.text
      width: sz
      height: sz
      anchors.centerIn: parent

      Rectangle {
        x: 0
        y: 0
        width: barBrandMark.lw
        height: barBrandMark.height
        radius: barBrandMark.rad
        color: root.hasSkipped
          ? Commons.Color.urgent
          : (root.coloredIcon ? Commons.Color.accent : barBrandMark.monoColor)
      }
      Rectangle {
        x: barBrandMark.lw + barBrandMark.gap
        y: 0
        width: barBrandMark.width - x
        height: barBrandMark.th
        radius: barBrandMark.rad
        color: root.hasSkipped
          ? Qt.alpha(Commons.Color.urgent, 0.72)
          : (root.coloredIcon
              ? (root.watcherRunning ? Qt.alpha(root.healthyColor, 0.85) : Qt.alpha(root.warnColor, 0.72))
              : Qt.alpha(barBrandMark.monoColor, root.watcherRunning ? 0.80 : 0.48))
      }
      Rectangle {
        x: barBrandMark.lw + barBrandMark.gap
        y: barBrandMark.th + barBrandMark.gap
        width: barBrandMark.width - x
        height: barBrandMark.height - y
        radius: barBrandMark.rad
        color: root.hasSkipped
          ? Qt.alpha(Commons.Color.urgent, 0.45)
          : (root.coloredIcon
              ? (root.watcherRunning ? root.healthyColor : Qt.alpha(Commons.Color.popups.text, 0.35))
              : Qt.alpha(barBrandMark.monoColor, root.watcherRunning ? 0.58 : 0.25))
      }

      // Subtle pulse ONLY while actively restoring; healthy icon stays completely still.
      SequentialAnimation on opacity {
        running: root.restoreActive
        loops: Animation.Infinite
        NumberAnimation { to: 0.55; duration: typeof Style.duration === "function" ? Style.duration(280) : 280; easing.type: Easing.OutCubic }
        NumberAnimation { to: 1.0; duration: typeof Style.duration === "function" ? Style.duration(280) : 280; easing.type: Easing.OutCubic }
        onRunningChanged: if (!running) barBrandMark.opacity = 1.0
      }
    }

    // Priority indicator dot: recovery > watcher stopped > update available
    Rectangle {
      visible: root.hasSkipped || (!root.watcherRunning && !root.restoreActive && !root.sessionEnding) || (root.updateAvailable && !root.restoreActive)
      width: Style.space(5)
      height: Style.space(5)
      radius: width / 2
      color: root.hasSkipped
        ? Commons.Color.urgent
        : (!root.watcherRunning ? root.warnColor : Commons.Color.accent)
      anchors.top: parent.top
      anchors.right: parent.right
      anchors.topMargin: Style.space(5)
      anchors.rightMargin: Style.space(4)
    }
  }

  KeyboardPanel {
    id: popup
    anchorItem: root
    bar: root.bar
    owner: root
    open: root.popupOpen
    focusTarget: keyScope
    contentWidth: popup.fittedContentWidth(Style.space(360))
    contentHeight: popup.fittedContentHeight(column.implicitHeight)

    Column {
      id: column
      width: parent.width
      spacing: Style.space(10)

      FocusScope {
        id: keyScope
        width: 0
        height: 0
        focus: root.popupOpen
        Keys.onPressed: function(event) {
          // 1. Switch review mode: guard against accidental shortcuts or double submits.
          if (root.activePanel === "switchReview") {
            if (event.key === Qt.Key_Escape) {
              root.cancelSwitchReview()
              event.accepted = true
              return
            }
            if ((event.key === Qt.Key_Return || event.key === Qt.Key_Enter)
                && !root.switchPreviewLoading
                && root.switchPreviewError === ""
                && root.switchPreviewData
                && root.switchPreviewData.busyCount === 0
                && !root.switchSubmitting) {
              if (root.switchReviewMode === "restore") root.runRestore(root.switchReviewTarget)
              else root.runSwitch(root.switchReviewTarget)
              event.accepted = true
              return
            }
            event.accepted = true
            return
          }

          // 2. Overflow menu & Keyboard help modes
          if (root.activePanel === "menu" || root.activePanel === "help") {
            if (event.key === Qt.Key_Escape) {
              if (root.confirmDeletePrevious) root.confirmDeletePrevious = false
              else root.activePanel = "list"
              event.accepted = true
              return
            }
            if (event.key === Qt.Key_Question || event.text === "?") {
              root.confirmDeletePrevious = false
              root.activePanel = (root.activePanel === "help") ? "list" : "help"
              event.accepted = true
              return
            }
            return
          }

          // 3. Default list view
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
            } else if (root.hasAutosave && root.filterText === "") {
              root.runRestore("last")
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
          } else if (event.key === Qt.Key_Question || event.text === "?") {
            root.activePanel = "help"
            event.accepted = true
          } else if (event.key === Qt.Key_S) {
            if (items.length > 0 && root.selectedIndex >= 0 && root.selectedIndex < items.length) {
              root.requestSwitchPreview(items[root.selectedIndex].name)
            }
            event.accepted = true
          } else if (event.key === Qt.Key_E) {
            if (items.length > 0 && root.selectedIndex >= 0 && root.selectedIndex < items.length) {
              root.runOpenEmptyWs(items[root.selectedIndex].name)
            }
            event.accepted = true
          } else if (event.key === Qt.Key_B && root.hasPrevious) {
            root.requestSwitchPreview("previous")
            event.accepted = true
          } else if (event.key === Qt.Key_A) {
            root.runAgent()
            event.accepted = true
          }
        }
      }

      // ── 1. HEADER & MONITOR/AUTOSAVE SUMMARY ────────────────────────────
      Column {
        width: parent.width
        spacing: Style.space(6)

        // Brand mark + Encore | ● Watching + •••
        Item {
          width: parent.width
          height: Math.max(Style.space(24), titleText.implicitHeight)

          Row {
            id: brandRow
            anchors.left: parent.left
            anchors.verticalCenter: parent.verticalCenter
            spacing: Style.space(8)

            Item {
              id: brandMark
              readonly property int sz: Style.space(20)
              readonly property int gap: Math.max(2, Style.space(2))
              readonly property int lw: Math.round(sz * 0.48)
              readonly property int th: Math.round(sz * 0.48)
              width: sz
              height: sz
              anchors.verticalCenter: parent.verticalCenter

              Rectangle {
                x: 0; y: 0
                width: brandMark.lw; height: brandMark.height
                radius: Style.space(3)
                color: Commons.Color.accent
              }
              Rectangle {
                x: brandMark.lw + brandMark.gap; y: 0
                width: brandMark.width - x; height: brandMark.th
                radius: Style.space(3)
                color: Qt.alpha(root.healthyColor, 0.85)
              }
              Rectangle {
                x: brandMark.lw + brandMark.gap; y: brandMark.th + brandMark.gap
                width: brandMark.width - x; height: brandMark.height - y
                radius: Style.space(3)
                color: root.healthyColor
              }
            }

            Text {
              id: titleText
              textFormat: Text.PlainText
              text: strings.t("title")
              color: Commons.Color.popups.text
              font.family: Style.font.family
              font.pixelSize: Style.font.subtitle
              font.bold: true
              anchors.verticalCenter: parent.verticalCenter
            }
          }

          Row {
            anchors.right: parent.right
            anchors.verticalCenter: parent.verticalCenter
            spacing: Style.space(10)

            Row {
              spacing: Style.space(6)
              anchors.verticalCenter: parent.verticalCenter

              Rectangle {
                width: Style.space(7)
                height: Style.space(7)
                radius: width / 2
                color: root.statusDotColor()
                anchors.verticalCenter: parent.verticalCenter
              }

              Text {
                textFormat: Text.PlainText
                text: root.statusLabel()
                color: root.watcherRunning && !root.sessionEnding
                  ? Commons.Color.popups.text
                  : root.warnColor
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                font.bold: !root.watcherRunning || root.restoreActive
                anchors.verticalCenter: parent.verticalCenter
              }
            }

            // Overflow menu trigger (•••)
            Rectangle {
              id: menuTrigger
              width: Style.space(26)
              height: Style.space(22)
              radius: Style.space(5)
              anchors.verticalCenter: parent.verticalCenter
              color: (menuBtnMouse.containsMouse || root.activePanel === "menu")
                ? Qt.alpha(Commons.Color.popups.text, 0.12)
                : "transparent"

              Behavior on color {
                ColorAnimation { duration: root.hoverDuration; easing.type: Easing.OutCubic }
              }

              Text {
                anchors.centerIn: parent
                textFormat: Text.PlainText
                text: "•••"
                color: (menuBtnMouse.containsMouse || root.activePanel === "menu")
                  ? Commons.Color.popups.text
                  : Qt.alpha(Commons.Color.popups.text, 0.72)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                font.bold: true
              }

              Rectangle {
                visible: root.updateAvailable
                width: Style.space(5)
                height: Style.space(5)
                radius: width / 2
                color: Commons.Color.accent
                anchors.top: parent.top
                anchors.right: parent.right
                anchors.topMargin: Style.space(2)
                anchors.rightMargin: Style.space(2)
              }

              MouseArea {
                id: menuBtnMouse
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: {
                  root.confirmDeletePrevious = false
                  if (root.activePanel === "menu") root.activePanel = "list"
                  else {
                    if (root.activePanel === "switchReview") root.cancelSwitchReview()
                    root.activePanel = "menu"
                  }
                  keyScope.forceActiveFocus()
                }
              }

              Ui.PanelToolTip {
                visible: menuBtnMouse.containsMouse
                text: strings.t("menu.tooltip")
              }
            }
          }
        }

        // Monitor profile + Autosaved timestamp (single line)
        Item {
          width: parent.width
          height: Math.max(monText.implicitHeight, autoTimeText.implicitHeight)
          visible: root.monitorProfile !== "" || root.hasAutosave || (root.savedCount === 0 && root.backupCount === 0)

          Row {
            anchors.left: parent.left
            anchors.verticalCenter: parent.verticalCenter
            spacing: Style.space(6)
            visible: root.monitorProfile !== ""

            Text {
              textFormat: Text.PlainText
              text: "󰍹"
              color: Qt.alpha(Commons.Color.popups.text, 0.58)
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              anchors.verticalCenter: parent.verticalCenter
            }

            Text {
              id: monText
              textFormat: Text.PlainText
              text: root.monitorProfile.replace(/_/g, " + ")
              color: Qt.alpha(Commons.Color.popups.text, 0.68)
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              elide: Text.ElideRight
              width: Math.min(implicitWidth, column.width * 0.52)
              anchors.verticalCenter: parent.verticalCenter
            }
          }

          Text {
            id: autoTimeText
            anchors.right: parent.right
            anchors.verticalCenter: parent.verticalCenter
            textFormat: Text.PlainText
            text: root.hasAutosave
              ? strings.t("autosave.label").arg(root.formatSavedTime(root.autosaveTime, false))
              : strings.t("autosave.none")
            color: Qt.alpha(Commons.Color.popups.text, 0.62)
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
            elide: Text.ElideRight
          }
        }
      }

      // Hairline divider
      Rectangle {
        width: parent.width
        height: 1
        color: Qt.alpha(Commons.Color.popups.text, 0.12)
      }

      // ── RECOVERY BANNER (only when `last-skipped` exists) ───────────────
      Rectangle {
        visible: root.hasSkipped
        width: parent.width
        radius: Style.space(6)
        color: Qt.alpha(Commons.Color.urgent, 0.14)
        border.color: Qt.alpha(Commons.Color.urgent, 0.45)
        border.width: 1
        implicitHeight: skippedCol.implicitHeight + Style.space(14)

        Column {
          id: skippedCol
          anchors {
            left: parent.left
            right: parent.right
            verticalCenter: parent.verticalCenter
            margins: Style.space(9)
          }
          spacing: Style.space(6)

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
            radius: Style.space(5)
            color: skippedHover.containsMouse ? Qt.alpha(Commons.Color.urgent, 0.36) : Qt.alpha(Commons.Color.urgent, 0.24)
            implicitWidth: skippedBtnText.implicitWidth + Style.space(14)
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

      // ── 2. QUICK ROWS: LATEST AUTOSAVE + SWITCH BACK ────────────────────
      Column {
        visible: (root.hasAutosave || root.hasPrevious) && root.activePanel !== "menu" && root.activePanel !== "help"
        enabled: root.activePanel === "list"
        opacity: root.activePanel === "switchReview" ? 0.45 : 1.0
        width: parent.width
        spacing: Style.space(4)

        Behavior on opacity {
          NumberAnimation { duration: root.hoverDuration; easing.type: Easing.OutCubic }
        }

        // Consolidated Latest autosave row (eliminates triple repetition of `last`).
        // Only the explicit Restore button on the right triggers restore so clicking
        // the status text never unexpectedly fires a restore.
        Rectangle {
          visible: root.hasAutosave
          width: parent.width
          radius: Style.space(7)
          color: "transparent"
          implicitHeight: latestCol.implicitHeight + Style.space(12)

          Row {
            anchors {
              left: parent.left
              right: parent.right
              verticalCenter: parent.verticalCenter
              leftMargin: Style.space(6)
              rightMargin: Style.space(6)
            }
            spacing: Style.space(10)

            Text {
              id: latestLeadIcon
              width: Style.space(18)
              horizontalAlignment: Text.AlignHCenter
              textFormat: Text.PlainText
              text: root.layoutName === "last" ? "✓" : "󰁯"
              color: root.layoutName === "last" ? root.healthyColor : Qt.alpha(Commons.Color.popups.text, 0.58)
              font.family: Style.font.family
              font.pixelSize: Style.font.body
              font.bold: root.layoutName === "last"
              anchors.verticalCenter: parent.verticalCenter
            }

            Column {
              id: latestCol
              width: parent.width - latestLeadIcon.width - latestRestoreIcon.width - Style.space(20)
              spacing: Style.space(2)
              anchors.verticalCenter: parent.verticalCenter

              Text {
                width: parent.width
                textFormat: Text.PlainText
                text: strings.t("autosave.title")
                color: Commons.Color.popups.text
                font.family: Style.font.family
                font.pixelSize: Style.font.body
                font.bold: true
                elide: Text.ElideRight
              }

              Text {
                width: parent.width
                textFormat: Text.PlainText
                text: root.formatWindowsAndWorkspaces(root.autosaveWindows, root.autosaveWorkspaces)
                color: Qt.alpha(Commons.Color.popups.text, 0.62)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                elide: Text.ElideRight
              }
            }

            Rectangle {
              id: latestRestoreIcon
              width: Style.space(28)
              height: Style.space(26)
              radius: Style.space(6)
              anchors.verticalCenter: parent.verticalCenter
              color: latestRestoreMouse.containsMouse
                ? Qt.alpha(Commons.Color.popups.text, 0.14)
                : Qt.alpha(Commons.Color.popups.text, 0.05)
              border.width: 1
              border.color: latestRestoreMouse.containsMouse
                ? Qt.alpha(Commons.Color.popups.text, 0.28)
                : Qt.alpha(Commons.Color.popups.text, 0.12)

              Behavior on color {
                ColorAnimation { duration: root.hoverDuration; easing.type: Easing.OutCubic }
              }

              Text {
                anchors.centerIn: parent
                textFormat: Text.PlainText
                text: "󰑐"
                color: latestRestoreMouse.containsMouse
                  ? Commons.Color.popups.text
                  : Qt.alpha(Commons.Color.popups.text, 0.78)
                font.family: Style.font.family
                font.pixelSize: Style.font.body
              }

              MouseArea {
                id: latestRestoreMouse
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: root.runRestore("last")
              }

              Ui.PanelToolTip {
                visible: latestRestoreMouse.containsMouse
                text: strings.t("autosave.restoreTooltip")
              }
            }
          }
        }

        // Switch back row (shown only when `previous` exists; routes through switch preview)
        Rectangle {
          visible: root.hasPrevious
          width: parent.width
          radius: Style.space(7)
          color: prevMouse.containsMouse
            ? Qt.alpha(Commons.Color.popups.text, 0.07)
            : "transparent"
          implicitHeight: prevCol.implicitHeight + Style.space(12)

          Behavior on color {
            ColorAnimation { duration: root.hoverDuration; easing.type: Easing.OutCubic }
          }

          MouseArea {
            id: prevMouse
            anchors.fill: parent
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            onClicked: root.requestSwitchPreview("previous")
          }

          Row {
            anchors {
              left: parent.left
              right: parent.right
              verticalCenter: parent.verticalCenter
              leftMargin: Style.space(6)
              rightMargin: Style.space(6)
            }
            spacing: Style.space(10)

            Text {
              id: prevLeadIcon
              width: Style.space(18)
              horizontalAlignment: Text.AlignHCenter
              textFormat: Text.PlainText
              text: "󰕌"
              color: Commons.Color.accent
              font.family: Style.font.family
              font.pixelSize: Style.font.body
              anchors.verticalCenter: parent.verticalCenter
            }

            Column {
              id: prevCol
              width: parent.width - prevLeadIcon.width - prevKeycap.width - Style.space(20)
              spacing: Style.space(2)
              anchors.verticalCenter: parent.verticalCenter

              Text {
                width: parent.width
                textFormat: Text.PlainText
                text: strings.t("action.switchBack")
                color: Commons.Color.popups.text
                font.family: Style.font.family
                font.pixelSize: Style.font.body
                font.bold: true
                elide: Text.ElideRight
              }

              Text {
                width: parent.width
                visible: root.previousWindows > 0 || root.previousTime !== ""
                textFormat: Text.PlainText
                text: root.previousTime !== ""
                  ? strings.t("previous.meta").arg(root.formatWindows(root.previousWindows)).arg(root.formatSavedTime(root.previousTime, false))
                  : root.formatWindows(root.previousWindows)
                color: Qt.alpha(Commons.Color.popups.text, 0.62)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                elide: Text.ElideRight
              }
            }

            Rectangle {
              id: prevKeycap
              width: Style.space(28)
              height: Style.space(26)
              radius: Style.space(6)
              anchors.verticalCenter: parent.verticalCenter
              color: Qt.alpha(Commons.Color.popups.text, 0.08)
              border.width: 1
              border.color: Qt.alpha(Commons.Color.popups.text, 0.18)

              Text {
                anchors.centerIn: parent
                textFormat: Text.PlainText
                text: "B"
                color: Qt.alpha(Commons.Color.popups.text, 0.85)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                font.bold: true
              }
            }
          }
        }
      }

      // Hairline divider separating quick rows from middle panel
      Rectangle {
        visible: (root.hasAutosave || root.hasPrevious) && root.activePanel !== "menu" && root.activePanel !== "help"
        width: parent.width
        height: 1
        color: Qt.alpha(Commons.Color.popups.text, 0.12)
      }

      // ── 3A. DEFAULT MIDDLE PANEL: SAVED LAYOUTS + BACKUPS ───────────────
      Column {
        visible: root.activePanel === "list"
        width: parent.width
        spacing: Style.space(8)

        // SAVED LAYOUTS header + search trigger (🔍 /)
        Item {
          width: parent.width
          height: Math.max(savedHeading.implicitHeight, searchToggle.implicitHeight)

          Text {
            id: savedHeading
            anchors.left: parent.left
            anchors.verticalCenter: parent.verticalCenter
            textFormat: Text.PlainText
            text: strings.t("section.saved")
            color: Qt.alpha(Commons.Color.popups.text, 0.56)
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
            font.bold: true
            font.letterSpacing: 0.6
          }

          Rectangle {
            id: searchToggle
            anchors.right: parent.right
            anchors.verticalCenter: parent.verticalCenter
            radius: Style.space(5)
            color: (searchMouse.containsMouse || root.filtering)
              ? Qt.alpha(Commons.Color.popups.text, 0.10)
              : "transparent"
            implicitWidth: searchRow.implicitWidth + Style.space(10)
            implicitHeight: searchRow.implicitHeight + Style.space(4)

            Row {
              id: searchRow
              anchors.centerIn: parent
              spacing: Style.space(5)

              Text {
                textFormat: Text.PlainText
                text: "󰍉"
                color: (searchMouse.containsMouse || root.filtering)
                  ? Commons.Color.popups.text
                  : Qt.alpha(Commons.Color.popups.text, 0.65)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
              }

              Text {
                textFormat: Text.PlainText
                text: "/"
                color: Qt.alpha(Commons.Color.popups.text, 0.52)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
              }
            }

            MouseArea {
              id: searchMouse
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: {
                if (root.filtering && root.filterText === "") root.filtering = false
                else {
                  root.filtering = true
                  keyScope.forceActiveFocus()
                }
              }
            }

            Ui.PanelToolTip {
              visible: searchMouse.containsMouse
              text: strings.t("filter.tooltip")
            }
          }
        }

        // Inline filter input bar (triggered via `/` or clicking search icon)
        Rectangle {
          visible: root.filtering || root.filterText !== ""
          width: parent.width
          radius: Style.space(6)
          color: Qt.alpha(Commons.Color.accent, 0.10)
          border.width: 1
          border.color: Qt.alpha(Commons.Color.accent, 0.45)
          implicitHeight: filterRowText.implicitHeight + Style.space(10)

          Text {
            id: filterRowText
            anchors {
              left: parent.left
              right: clearFilterBtn.left
              verticalCenter: parent.verticalCenter
              leftMargin: Style.space(10)
              rightMargin: Style.space(6)
            }
            textFormat: Text.PlainText
            text: root.filterText !== "" ? ("/ " + root.plain(root.filterText)) : ("/ " + strings.t("filter.placeholder"))
            color: root.filterText !== "" ? Commons.Color.popups.text : Qt.alpha(Commons.Color.popups.text, 0.58)
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
            elide: Text.ElideRight
          }

          Rectangle {
            id: clearFilterBtn
            anchors.right: parent.right
            anchors.verticalCenter: parent.verticalCenter
            anchors.rightMargin: Style.space(6)
            width: Style.space(18)
            height: Style.space(18)
            radius: Style.space(4)
            color: clearFilterMouse.containsMouse ? Qt.alpha(Commons.Color.popups.text, 0.15) : "transparent"

            Text {
              anchors.centerIn: parent
              textFormat: Text.PlainText
              text: "×"
              color: Qt.alpha(Commons.Color.popups.text, 0.72)
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
            }

            MouseArea {
              id: clearFilterMouse
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: {
                root.filterText = ""
                root.filtering = false
                root.clampSelection()
              }
            }

            Ui.PanelToolTip {
              visible: clearFilterMouse.containsMouse
              text: strings.t("filter.clearTooltip")
            }
          }
        }

        // Scrollable Saved Layouts + Collapsible Backups
        Flickable {
          id: listFlick
          width: parent.width
          height: Math.min(listContent.implicitHeight, Style.space(300))
          contentWidth: width
          contentHeight: listContent.implicitHeight
          clip: true
          boundsBehavior: Flickable.StopAtBounds
          interactive: contentHeight > height

          QQC.ScrollBar.vertical: QQC.ScrollBar { policy: QQC.ScrollBar.AsNeeded }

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
            spacing: Style.space(8)

            // Empty states
            Text {
              visible: root.layoutEntries.length === 0
              width: parent.width
              topPadding: Style.space(6)
              bottomPadding: Style.space(6)
              textFormat: Text.PlainText
              text: strings.t("saved.empty")
              color: Qt.alpha(Commons.Color.popups.text, 0.56)
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
            }

            Text {
              visible: root.layoutEntries.length > 0 && root.filterText !== "" && root.filteredEntries().length === 0
              width: parent.width
              topPadding: Style.space(8)
              bottomPadding: Style.space(8)
              horizontalAlignment: Text.AlignHCenter
              textFormat: Text.PlainText
              text: strings.t("filter.empty")
              color: Qt.alpha(Commons.Color.popups.text, 0.62)
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
            }

            // Saved layout rows: focused row expands with icons, Restore & Switch →;
            // unfocused rows stay compact so buttons never shift under the pointer.
            Column {
              visible: root.filteredEntries().length > 0
              width: parent.width
              spacing: Style.space(6)

              Repeater {
                id: layoutRepeater
                model: root.filteredEntries()

                Rectangle {
                  id: layoutCard
                  required property var modelData
                  required property int index
                  readonly property bool isActive: modelData.name === root.layoutName
                  readonly property bool isFocused: index === root.selectedIndex
                  readonly property bool isTemplate: modelData.workspaces === 1

                  width: parent.width
                  radius: Style.space(8)
                  color: isFocused
                    ? Qt.alpha(Commons.Color.popups.text, 0.08)
                    : (rowBodyMouse.containsMouse ? Qt.alpha(Commons.Color.popups.text, 0.05) : "transparent")
                  border.width: isFocused ? 1 : 0
                  border.color: isFocused
                    ? Qt.alpha(Commons.Color.accent, 0.45)
                    : "transparent"
                  implicitHeight: (isFocused ? expandedCol.implicitHeight + Style.space(20) : compactRow.implicitHeight + Style.space(14))

                  Behavior on color {
                    ColorAnimation { duration: root.hoverDuration; easing.type: Easing.OutCubic }
                  }

                  MouseArea {
                    id: rowBodyMouse
                    anchors.fill: parent
                    hoverEnabled: true
                    cursorShape: layoutCard.isFocused ? Qt.ArrowCursor : Qt.PointingHandCursor
                    onClicked: {
                      if (!layoutCard.isFocused) {
                        root.selectedIndex = index
                      }
                    }
                  }

                  // Compact (unfocused) row
                  Item {
                    id: compactRow
                    visible: !layoutCard.isFocused
                    anchors {
                      left: parent.left
                      right: parent.right
                      verticalCenter: parent.verticalCenter
                      leftMargin: Style.space(10)
                      rightMargin: Style.space(10)
                    }
                    implicitHeight: Math.max(compactName.implicitHeight, compactDate.implicitHeight)

                    Row {
                      anchors.left: parent.left
                      anchors.verticalCenter: parent.verticalCenter
                      spacing: Style.space(6)

                      Text {
                        visible: layoutCard.isActive
                        textFormat: Text.PlainText
                        text: "✓"
                        color: root.healthyColor
                        font.family: Style.font.family
                        font.pixelSize: Style.font.body
                        font.bold: true
                        anchors.verticalCenter: parent.verticalCenter
                      }

                      Text {
                        id: compactName
                        textFormat: Text.PlainText
                        text: modelData.name
                        color: Commons.Color.popups.text
                        font.family: Style.font.family
                        font.pixelSize: Style.font.body
                        font.bold: layoutCard.isActive
                        elide: Text.ElideRight
                        width: Math.min(implicitWidth, compactRow.width - compactDate.implicitWidth - (layoutCard.isTemplate ? Style.space(52) : Style.space(28)))
                        anchors.verticalCenter: parent.verticalCenter
                      }

                      Rectangle {
                        visible: layoutCard.isTemplate
                        radius: Style.space(4)
                        color: Qt.alpha(Commons.Color.accent, 0.14)
                        border.width: 1
                        border.color: Qt.alpha(Commons.Color.accent, 0.32)
                        implicitWidth: compactWsTag.implicitWidth + Style.space(8)
                        implicitHeight: compactWsTag.implicitHeight + Style.space(2)
                        anchors.verticalCenter: parent.verticalCenter

                        Text {
                          id: compactWsTag
                          anchors.centerIn: parent
                          textFormat: Text.PlainText
                          text: "ws"
                          color: Commons.Color.accent
                          font.family: Style.font.family
                          font.pixelSize: Math.max(9, Style.font.caption - 1)
                          font.bold: true
                        }
                      }
                    }

                    Text {
                      id: compactDate
                      anchors.right: parent.right
                      anchors.verticalCenter: parent.verticalCenter
                      textFormat: Text.PlainText
                      text: root.formatWindows(modelData.windows) + " · " + root.formatSavedTime(modelData.savedLocal, false)
                      color: Qt.alpha(Commons.Color.popups.text, 0.58)
                      font.family: Style.font.family
                      font.pixelSize: Style.font.caption
                    }
                  }

                  // Expanded (focused) row matching Astra's reference card
                  Column {
                    id: expandedCol
                    visible: layoutCard.isFocused
                    anchors {
                      left: parent.left
                      right: parent.right
                      verticalCenter: parent.verticalCenter
                      leftMargin: Style.space(12)
                      rightMargin: Style.space(12)
                    }
                    spacing: Style.space(8)

                    // Top: title + timestamp, then "9 windows · 6 workspaces"
                    Column {
                      width: parent.width
                      spacing: Style.space(2)

                      Item {
                        width: parent.width
                        height: Math.max(expName.implicitHeight, expDate.implicitHeight)

                        Row {
                          anchors.left: parent.left
                          anchors.verticalCenter: parent.verticalCenter
                          spacing: Style.space(6)

                          Text {
                            visible: layoutCard.isActive
                            textFormat: Text.PlainText
                            text: "✓"
                            color: root.healthyColor
                            font.family: Style.font.family
                            font.pixelSize: Style.font.body
                            font.bold: true
                            anchors.verticalCenter: parent.verticalCenter
                          }

                          Text {
                            id: expName
                            textFormat: Text.PlainText
                            text: modelData.name
                            color: Commons.Color.popups.text
                            font.family: Style.font.family
                            font.pixelSize: Style.font.body
                            font.bold: true
                            elide: Text.ElideRight
                            width: Math.min(implicitWidth, expandedCol.width - expDate.implicitWidth - (layoutCard.isActive ? Style.space(24) : Style.space(10)) - (layoutCard.isTemplate ? Style.space(30) : 0))
                            anchors.verticalCenter: parent.verticalCenter
                          }

                          Rectangle {
                            visible: layoutCard.isTemplate
                            radius: Style.space(4)
                            color: Qt.alpha(Commons.Color.accent, 0.14)
                            border.width: 1
                            border.color: Qt.alpha(Commons.Color.accent, 0.32)
                            implicitWidth: expWsTag.implicitWidth + Style.space(8)
                            implicitHeight: expWsTag.implicitHeight + Style.space(2)
                            anchors.verticalCenter: parent.verticalCenter

                            Text {
                              id: expWsTag
                              anchors.centerIn: parent
                              textFormat: Text.PlainText
                              text: "ws"
                              color: Commons.Color.accent
                              font.family: Style.font.family
                              font.pixelSize: Math.max(9, Style.font.caption - 1)
                              font.bold: true
                            }
                          }
                        }

                        Text {
                          id: expDate
                          anchors.right: parent.right
                          anchors.verticalCenter: parent.verticalCenter
                          textFormat: Text.PlainText
                          text: root.formatSavedTime(modelData.savedLocal, false)
                          color: Qt.alpha(Commons.Color.popups.text, 0.58)
                          font.family: Style.font.family
                          font.pixelSize: Style.font.caption
                        }
                      }

                      Text {
                        width: parent.width
                        textFormat: Text.PlainText
                        text: root.formatWindowsAndWorkspaces(modelData.windows, modelData.workspaces)
                        color: Qt.alpha(Commons.Color.popups.text, 0.62)
                        font.family: Style.font.family
                        font.pixelSize: Style.font.caption
                        elide: Text.ElideRight
                      }
                    }

                    // Bottom: app icon strip on left | [+WS] Restore [Switch →] on right
                    Item {
                      width: parent.width
                      height: Math.max(Style.space(28), actionStrip.implicitHeight)

                      Row {
                        id: iconStripRow
                        anchors.left: parent.left
                        anchors.verticalCenter: parent.verticalCenter
                        spacing: Style.space(6)
                        width: Math.max(0, parent.width - actionStrip.implicitWidth - Style.space(8))
                        clip: true

                        Repeater {
                          model: modelData.icons
                          Rectangle {
                            required property string modelData
                            width: Style.space(22)
                            height: Style.space(22)
                            radius: Style.space(5)
                            color: Qt.alpha(Commons.Color.popups.text, 0.08)

                            Text {
                              anchors.centerIn: parent
                              textFormat: Text.PlainText
                              text: modelData
                              color: Qt.alpha(Commons.Color.popups.text, 0.86)
                              font.family: Style.font.family
                              font.pixelSize: Style.font.caption
                            }
                          }
                        }
                      }

                      Row {
                        id: actionStrip
                        anchors.right: parent.right
                        anchors.verticalCenter: parent.verticalCenter
                        spacing: Style.space(8)

                        // Optional +WS action for single-workspace templates
                        Rectangle {
                          visible: layoutCard.isTemplate
                          radius: Style.space(6)
                          anchors.verticalCenter: parent.verticalCenter
                          color: emptyWsMouse.containsMouse
                            ? Qt.alpha(Commons.Color.accent, 0.24)
                            : Qt.alpha(Commons.Color.accent, 0.12)
                          border.width: 1
                          border.color: Qt.alpha(Commons.Color.accent, 0.38)
                          implicitWidth: emptyWsLbl.implicitWidth + Style.space(10)
                          implicitHeight: Style.space(26)

                          Behavior on color {
                            ColorAnimation { duration: root.hoverDuration; easing.type: Easing.OutCubic }
                          }

                          Text {
                            id: emptyWsLbl
                            anchors.centerIn: parent
                            textFormat: Text.PlainText
                            text: strings.t("action.emptyWs")
                            color: Commons.Color.accent
                            font.family: Style.font.family
                            font.pixelSize: Style.font.caption
                            font.bold: true
                          }

                          MouseArea {
                            id: emptyWsMouse
                            anchors.fill: parent
                            hoverEnabled: true
                            cursorShape: Qt.PointingHandCursor
                            onClicked: function(mouse) {
                              mouse.accepted = true
                              root.runOpenEmptyWs(layoutCard.modelData.name)
                            }
                          }
                        }

                        // Quiet Restore action
                        Rectangle {
                          radius: Style.space(6)
                          anchors.verticalCenter: parent.verticalCenter
                          color: restoreBtnMouse.containsMouse
                            ? Qt.alpha(Commons.Color.popups.text, 0.12)
                            : "transparent"
                          implicitWidth: restoreBtnLbl.implicitWidth + Style.space(12)
                          implicitHeight: Style.space(26)

                          Behavior on color {
                            ColorAnimation { duration: root.hoverDuration; easing.type: Easing.OutCubic }
                          }

                          Text {
                            id: restoreBtnLbl
                            anchors.centerIn: parent
                            textFormat: Text.PlainText
                            text: strings.t("action.restore")
                            color: Commons.Color.popups.text
                            font.family: Style.font.family
                            font.pixelSize: Style.font.caption
                            font.bold: true
                          }

                          MouseArea {
                            id: restoreBtnMouse
                            anchors.fill: parent
                            hoverEnabled: true
                            cursorShape: Qt.PointingHandCursor
                            onClicked: function(mouse) {
                              mouse.accepted = true
                              root.runRestore(layoutCard.modelData.name)
                            }
                          }
                        }

                        // Filled warm-accent Switch → pill with subtle top sheen + tactile press
                        Rectangle {
                          radius: Style.space(6)
                          anchors.verticalCenter: parent.verticalCenter
                          clip: true
                          color: switchBtnMouse.containsMouse
                            ? Qt.lighter(Commons.Color.accent, 1.08)
                            : Commons.Color.accent
                          implicitWidth: switchBtnLbl.implicitWidth + Style.space(18)
                          implicitHeight: Style.space(26)
                          scale: switchBtnMouse.pressed ? 0.98 : 1.0

                          Behavior on color {
                            ColorAnimation { duration: root.hoverDuration; easing.type: Easing.OutCubic }
                          }
                          Behavior on scale {
                            NumberAnimation { duration: root.pressDuration; easing.type: Easing.OutCubic }
                          }

                          Rectangle {
                            anchors.left: parent.left
                            anchors.right: parent.right
                            anchors.top: parent.top
                            height: 1
                            color: "#33ffffff"
                          }

                          Text {
                            id: switchBtnLbl
                            anchors.centerIn: parent
                            textFormat: Text.PlainText
                            text: strings.t("action.switch")
                            color: root.accentFg
                            font.family: Style.font.family
                            font.pixelSize: Style.font.caption
                            font.bold: true
                          }

                          MouseArea {
                            id: switchBtnMouse
                            anchors.fill: parent
                            hoverEnabled: true
                            cursorShape: Qt.PointingHandCursor
                            onClicked: function(mouse) {
                              mouse.accepted = true
                              root.requestSwitchPreview(layoutCard.modelData.name)
                            }
                          }
                        }
                      }
                    }
                  }
                }
              }
            }

            // Collapsible Backups (`Backups (3) ›`)
            Column {
              visible: root.backupEntries.length > 0
              width: parent.width
              spacing: Style.space(4)

              Rectangle {
                width: parent.width
                radius: Style.space(6)
                color: backupToggleMouse.containsMouse ? Qt.alpha(Commons.Color.popups.text, 0.06) : "transparent"
                implicitHeight: Math.max(Style.space(28), backupToggleRow.implicitHeight + Style.space(8))

                Item {
                  id: backupToggleRow
                  anchors {
                    left: parent.left
                    right: parent.right
                    verticalCenter: parent.verticalCenter
                    leftMargin: Style.space(6)
                    rightMargin: Style.space(6)
                  }
                  implicitHeight: backupLbl.implicitHeight

                  Row {
                    anchors.left: parent.left
                    anchors.verticalCenter: parent.verticalCenter
                    spacing: Style.space(8)

                    Text {
                      textFormat: Text.PlainText
                      text: "󰋚"
                      color: Qt.alpha(Commons.Color.popups.text, 0.72)
                      font.family: Style.font.family
                      font.pixelSize: Style.font.body
                      anchors.verticalCenter: parent.verticalCenter
                    }

                    Text {
                      id: backupLbl
                      textFormat: Text.PlainText
                      text: strings.tn("section.backups", root.backupEntries.length).arg(root.formatNumber(root.backupEntries.length))
                      color: Commons.Color.popups.text
                      font.family: Style.font.family
                      font.pixelSize: Style.font.body
                      font.bold: true
                      anchors.verticalCenter: parent.verticalCenter
                    }
                  }

                  Text {
                    anchors.right: parent.right
                    anchors.verticalCenter: parent.verticalCenter
                    textFormat: Text.PlainText
                    text: root.showBackups ? "▾" : "›"
                    color: Qt.alpha(Commons.Color.popups.text, 0.62)
                    font.family: Style.font.family
                    font.pixelSize: Style.font.body
                  }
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
                  radius: Style.space(6)
                  color: bRowMouse.containsMouse ? Qt.alpha(Commons.Color.popups.text, 0.07) : "transparent"
                  implicitHeight: bRowItem.implicitHeight + Style.space(10)

                  Item {
                    id: bRowItem
                    anchors {
                      left: parent.left
                      right: parent.right
                      verticalCenter: parent.verticalCenter
                      leftMargin: Style.space(26)
                      rightMargin: Style.space(8)
                    }
                    implicitHeight: bTimeText.implicitHeight

                    Text {
                      id: bTimeText
                      anchors.left: parent.left
                      anchors.verticalCenter: parent.verticalCenter
                      textFormat: Text.PlainText
                      text: root.formatSavedTime(modelData.savedLocal, true)
                      color: Qt.alpha(Commons.Color.popups.text, 0.88)
                      font.family: Style.font.family
                      font.pixelSize: Style.font.caption
                      elide: Text.ElideRight
                      width: parent.width - bWinText.implicitWidth - Style.space(8)
                    }

                    Text {
                      id: bWinText
                      anchors.right: parent.right
                      anchors.verticalCenter: parent.verticalCenter
                      textFormat: Text.PlainText
                      text: root.formatWindows(modelData.windows)
                      color: Qt.alpha(Commons.Color.popups.text, 0.58)
                      font.family: Style.font.family
                      font.pixelSize: Style.font.caption
                    }
                  }

                  MouseArea {
                    id: bRowMouse
                    anchors.fill: parent
                    hoverEnabled: true
                    cursorShape: Qt.PointingHandCursor
                    onClicked: root.requestRestorePreview(modelData.name, root.formatSavedTime(modelData.savedLocal, true))
                  }
                }
              }
            }
          }
        }
      }

      // ── 3B. INLINE SWITCH REVIEW PANEL ──────────────────────────────────
      Column {
        visible: root.activePanel === "switchReview"
        width: parent.width
        spacing: Style.space(10)
        topPadding: Style.space(2)
        bottomPadding: Style.space(2)

        Text {
          width: parent.width
          textFormat: Text.PlainText
          text: root.switchReviewMode === "restore"
            ? strings.t("review.titleRestore").arg(root.plain(root.switchReviewLabel !== "" ? root.switchReviewLabel : root.switchReviewTarget))
            : (root.switchReviewTarget === "previous"
                ? strings.t("review.titlePrevious")
                : strings.t("review.title").arg(root.plain(root.switchReviewTarget)))
          color: Commons.Color.popups.text
          font.family: Style.font.family
          font.pixelSize: Style.font.subtitle
          font.bold: true
          wrapMode: Text.WordWrap
        }

        // Loading state
        Text {
          visible: root.switchPreviewLoading
          width: parent.width
          textFormat: Text.PlainText
          text: strings.t("review.loading")
          color: Qt.alpha(Commons.Color.popups.text, 0.68)
          font.family: Style.font.family
          font.pixelSize: Style.font.body
        }

        // Preview error fallback (never auto-switches!)
        Rectangle {
          visible: !root.switchPreviewLoading && root.switchPreviewError !== ""
          width: parent.width
          radius: Style.space(7)
          color: Qt.alpha(Commons.Color.urgent, 0.14)
          border.width: 1
          border.color: Qt.alpha(Commons.Color.urgent, 0.42)
          implicitHeight: errText.implicitHeight + Style.space(16)

          Text {
            id: errText
            anchors {
              left: parent.left
              right: parent.right
              verticalCenter: parent.verticalCenter
              margins: Style.space(8)
            }
            textFormat: Text.PlainText
            text: root.switchPreviewError
            color: Commons.Color.popups.text
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
            wrapMode: Text.WordWrap
          }
        }

        // Preview loaded: Keep N · Open M · Close K + Closing apps + Busy warning
        Column {
          visible: !root.switchPreviewLoading && root.switchPreviewError === "" && root.switchPreviewData !== null
          width: parent.width
          spacing: Style.space(8)

          Row {
            spacing: Style.space(14)

            Text {
              textFormat: Text.PlainText
              text: strings.t("review.keep").arg(root.formatNumber(root.switchPreviewData ? root.switchPreviewData.keep : 0))
              color: Qt.alpha(Commons.Color.popups.text, 0.84)
              font.family: Style.font.family
              font.pixelSize: Style.font.body
              font.bold: true
            }

            Text {
              textFormat: Text.PlainText
              text: strings.t("review.open").arg(root.formatNumber(root.switchPreviewData ? root.switchPreviewData.open : 0))
              color: root.healthyColor
              font.family: Style.font.family
              font.pixelSize: Style.font.body
              font.bold: true
            }

            Text {
              textFormat: Text.PlainText
              text: strings.t("review.close").arg(root.formatNumber(root.switchPreviewData ? root.switchPreviewData.close : 0))
              color: (root.switchPreviewData && root.switchPreviewData.close > 0)
                ? Commons.Color.urgent
                : Qt.alpha(Commons.Color.popups.text, 0.56)
              font.family: Style.font.family
              font.pixelSize: Style.font.body
              font.bold: true
            }
          }

          // Closing app names (expandable when > 4 apps)
          Column {
            visible: root.switchPreviewData && root.switchPreviewData.closingApps && root.switchPreviewData.closingApps.length > 0
            width: parent.width
            spacing: Style.space(4)

            Text {
              width: parent.width
              textFormat: Text.PlainText
              text: {
                if (!root.switchPreviewData || !root.switchPreviewData.closingApps) return ""
                var list = root.switchPreviewData.closingApps
                var shown = root.switchPreviewExpandedApps ? list : list.slice(0, 4)
                return strings.t("review.closing").arg(shown.join(", "))
              }
              color: Qt.alpha(Commons.Color.popups.text, 0.74)
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              wrapMode: Text.WordWrap
            }

            Text {
              visible: root.switchPreviewData && root.switchPreviewData.closingApps && root.switchPreviewData.closingApps.length > 4
              textFormat: Text.PlainText
              text: root.switchPreviewExpandedApps
                ? strings.t("review.lessApps")
                : strings.t("review.moreApps").arg(root.formatNumber(root.switchPreviewData ? (root.switchPreviewData.closingApps.length - 4) : 0))
              color: Commons.Color.accent
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              font.bold: true

              MouseArea {
                anchors.fill: parent
                cursorShape: Qt.PointingHandCursor
                onClicked: root.switchPreviewExpandedApps = !root.switchPreviewExpandedApps
              }
            }
          }

          Text {
            visible: root.switchPreviewData && root.switchPreviewData.close === 0
            width: parent.width
            textFormat: Text.PlainText
            text: root.switchReviewMode === "restore"
              ? (root.switchPreviewData && root.switchPreviewData.open === 0
                  ? strings.t("review.alreadyOpen")
                  : strings.t("review.restoreNote"))
              : strings.t("review.noClosures")
            color: Qt.alpha(Commons.Color.popups.text, 0.68)
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
            wrapMode: Text.WordWrap
          }

          // Active-work busy warning block
          Rectangle {
            visible: root.switchPreviewData && root.switchPreviewData.busyCount > 0
            width: parent.width
            radius: Style.space(7)
            color: Qt.alpha(Commons.Color.urgent, 0.16)
            border.width: 1
            border.color: Qt.alpha(Commons.Color.urgent, 0.50)
            implicitHeight: busyCol.implicitHeight + Style.space(16)

            Column {
              id: busyCol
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
                text: "⚠ " + strings.tn("review.busyTitle", root.switchPreviewData ? root.switchPreviewData.busyCount : 0)
                  .arg(root.formatNumber(root.switchPreviewData ? root.switchPreviewData.busyCount : 0))
                color: Commons.Color.urgent
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                font.bold: true
                wrapMode: Text.WordWrap
              }

              Repeater {
                model: (root.switchPreviewData && root.switchPreviewData.busyItems)
                  ? root.switchPreviewData.busyItems.slice(0, 4)
                  : []

                Text {
                  required property var modelData
                  width: parent.width
                  textFormat: Text.PlainText
                  text: "• " + modelData.program + (modelData.source !== "" ? (" · " + modelData.source) : "")
                  color: Commons.Color.popups.text
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption
                  elide: Text.ElideRight
                }
              }

              Text {
                width: parent.width
                textFormat: Text.PlainText
                text: strings.t("review.busyHint")
                color: Qt.alpha(Commons.Color.popups.text, 0.72)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                wrapMode: Text.WordWrap
              }
            }
          }
        }

        // Review action buttons (right-aligned: Cancel | Confirm switch / Open Encore)
        Row {
          anchors.right: parent.right
          spacing: Style.space(8)
          topPadding: Style.space(2)

          Rectangle {
            radius: Style.space(7)
            color: cancelRevMouse.containsMouse
              ? Qt.alpha(Commons.Color.popups.text, 0.14)
              : Qt.alpha(Commons.Color.popups.text, 0.08)
            border.width: 1
            border.color: Qt.alpha(Commons.Color.popups.text, 0.18)
            implicitWidth: cancelRevLbl.implicitWidth + Style.space(22)
            implicitHeight: Style.space(32)

            Behavior on color {
              ColorAnimation { duration: root.hoverDuration; easing.type: Easing.OutCubic }
            }

            Text {
              id: cancelRevLbl
              anchors.centerIn: parent
              textFormat: Text.PlainText
              text: strings.t("action.cancel")
              color: Commons.Color.popups.text
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              font.bold: true
            }

            MouseArea {
              id: cancelRevMouse
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: root.cancelSwitchReview()
            }
          }

          // Confirm switch button (shown when preview succeeded and no busy blockers)
          Rectangle {
            visible: !root.switchPreviewLoading
              && root.switchPreviewError === ""
              && root.switchPreviewData !== null
              && root.switchPreviewData.busyCount === 0
            radius: Style.space(7)
            clip: true
            color: confirmRevMouse.containsMouse
              ? Qt.lighter(Commons.Color.accent, 1.08)
              : Commons.Color.accent
            implicitWidth: confirmRevLbl.implicitWidth + Style.space(22)
            implicitHeight: Style.space(32)
            scale: confirmRevMouse.pressed ? 0.98 : 1.0

            Behavior on color {
              ColorAnimation { duration: root.hoverDuration; easing.type: Easing.OutCubic }
            }
            Behavior on scale {
              NumberAnimation { duration: root.pressDuration; easing.type: Easing.OutCubic }
            }

            Rectangle {
              anchors.left: parent.left
              anchors.right: parent.right
              anchors.top: parent.top
              height: 1
              color: "#33ffffff"
            }

            Text {
              id: confirmRevLbl
              anchors.centerIn: parent
              textFormat: Text.PlainText
              text: root.switchReviewMode === "restore"
                ? strings.t("review.confirmRestore")
                : strings.t("review.confirm")
              color: root.accentFg
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              font.bold: true
            }

            MouseArea {
              id: confirmRevMouse
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: {
                if (root.switchReviewMode === "restore") root.runRestore(root.switchReviewTarget)
                else root.runSwitch(root.switchReviewTarget)
              }
            }
          }

          // Fallback Open Encore button when preview failed or busy tasks block direct switch
          Rectangle {
            visible: !root.switchPreviewLoading
              && (root.switchPreviewError !== "" || (root.switchPreviewData !== null && root.switchPreviewData.busyCount > 0))
            radius: Style.space(7)
            clip: true
            color: openMgrRevMouse.containsMouse
              ? Qt.lighter(Commons.Color.accent, 1.08)
              : Commons.Color.accent
            implicitWidth: openMgrRevLbl.implicitWidth + Style.space(20)
            implicitHeight: Style.space(32)
            scale: openMgrRevMouse.pressed ? 0.98 : 1.0

            Behavior on color {
              ColorAnimation { duration: root.hoverDuration; easing.type: Easing.OutCubic }
            }
            Behavior on scale {
              NumberAnimation { duration: root.pressDuration; easing.type: Easing.OutCubic }
            }

            Rectangle {
              anchors.left: parent.left
              anchors.right: parent.right
              anchors.top: parent.top
              height: 1
              color: "#33ffffff"
            }

            Text {
              id: openMgrRevLbl
              anchors.centerIn: parent
              textFormat: Text.PlainText
              text: strings.t("action.openUi") + " ↗"
              color: root.accentFg
              font.family: Style.font.family
              font.pixelSize: Style.font.caption
              font.bold: true
            }

            MouseArea {
              id: openMgrRevMouse
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: root.openUi("")
            }
          }
        }
      }

      // ── 3C. OVERFLOW MENU (•••) ─────────────────────────────────────────
      Column {
        visible: root.activePanel === "menu"
        width: parent.width
        spacing: Style.space(4)

        // Two-step confirmation for deleting `previous` snapshot
        Column {
          visible: root.confirmDeletePrevious
          width: parent.width
          spacing: Style.space(8)
          topPadding: Style.space(4)
          bottomPadding: Style.space(4)

          Text {
            width: parent.width
            textFormat: Text.PlainText
            text: strings.t("menu.deletePreviousConfirmTitle")
            color: Commons.Color.popups.text
            font.family: Style.font.family
            font.pixelSize: Style.font.body
            font.bold: true
          }

          Text {
            width: parent.width
            textFormat: Text.PlainText
            text: strings.t("menu.deletePreviousConfirmBody")
            color: Qt.alpha(Commons.Color.popups.text, 0.72)
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
            wrapMode: Text.WordWrap
          }

          Row {
            anchors.right: parent.right
            spacing: Style.space(8)

            Rectangle {
              radius: Style.space(6)
              color: delCancelMouse.containsMouse
                ? Qt.alpha(Commons.Color.popups.text, 0.14)
                : Qt.alpha(Commons.Color.popups.text, 0.08)
              border.width: 1
              border.color: Qt.alpha(Commons.Color.popups.text, 0.18)
              implicitWidth: delCancelLbl.implicitWidth + Style.space(18)
              implicitHeight: Style.space(28)

              Text {
                id: delCancelLbl
                anchors.centerIn: parent
                textFormat: Text.PlainText
                text: strings.t("action.cancel")
                color: Commons.Color.popups.text
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                font.bold: true
              }

              MouseArea {
                id: delCancelMouse
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: root.confirmDeletePrevious = false
              }
            }

            Rectangle {
              radius: Style.space(6)
              color: delConfirmMouse.containsMouse
                ? Qt.alpha(Commons.Color.urgent, 0.90)
                : Commons.Color.urgent
              implicitWidth: delConfirmLbl.implicitWidth + Style.space(18)
              implicitHeight: Style.space(28)

              Text {
                id: delConfirmLbl
                anchors.centerIn: parent
                textFormat: Text.PlainText
                text: strings.t("menu.deletePreviousConfirmAction")
                color: "#ffffff"
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                font.bold: true
              }

              MouseArea {
                id: delConfirmMouse
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: root.executeDeletePrevious()
              }
            }
          }
        }

        // Standard menu rows
        Column {
          visible: !root.confirmDeletePrevious
          width: parent.width
          spacing: Style.space(2)

          Repeater {
            model: [
              { id: "settings", icon: "⚙", label: strings.t("menu.settings"), trailing: "", danger: false, accent: false, visible: true },
              { id: "barIcon", icon: "󰏘", label: strings.t("menu.barIcon"), trailing: root.coloredIcon ? strings.t("menu.barIconColor") : strings.t("menu.barIconMono"), danger: false, accent: root.coloredIcon, visible: true },
              { id: "shortcuts", icon: "⌨", label: strings.t("menu.shortcuts"), trailing: "?", danger: false, accent: false, visible: true },
              { id: "backups", icon: "󰋚", label: strings.t("menu.backups"), trailing: root.backupCount > 0 ? root.formatNumber(root.backupCount) : "", danger: false, accent: false, visible: root.backupCount > 0 },
              { id: "update", icon: "󰚰", label: root.updateAvailable && root.latestVersion !== "" ? strings.t("update.available").arg(root.latestVersion) : (root.updateChecking ? strings.t("update.checking") : strings.t("menu.checkUpdates")), trailing: (!root.updateAvailable && !root.updateChecking) ? strings.t("update.upToDate") : "", danger: false, accent: root.updateAvailable, visible: true },
              { id: "deletePrev", icon: "󰆴", label: strings.t("menu.deletePrevious"), trailing: "", danger: true, accent: false, visible: root.hasPrevious }
            ]

            Rectangle {
              required property var modelData
              visible: modelData.visible
              width: parent.width
              radius: Style.space(6)
              color: mItemMouse.containsMouse
                ? (modelData.danger ? Qt.alpha(Commons.Color.urgent, 0.16) : Qt.alpha(Commons.Color.popups.text, 0.08))
                : "transparent"
              implicitHeight: visible ? Style.space(32) : 0

              Row {
                anchors {
                  left: parent.left
                  right: parent.right
                  verticalCenter: parent.verticalCenter
                  leftMargin: Style.space(8)
                  rightMargin: Style.space(8)
                }
                spacing: Style.space(8)

                Text {
                  width: Style.space(16)
                  horizontalAlignment: Text.AlignHCenter
                  textFormat: Text.PlainText
                  text: modelData.icon
                  color: modelData.danger
                    ? Commons.Color.urgent
                    : (modelData.accent ? Commons.Color.accent : Qt.alpha(Commons.Color.popups.text, 0.72))
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption
                  anchors.verticalCenter: parent.verticalCenter
                }

                Text {
                  textFormat: Text.PlainText
                  text: modelData.label
                  color: modelData.danger
                    ? Commons.Color.urgent
                    : (modelData.accent ? Commons.Color.accent : Commons.Color.popups.text)
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption
                  font.bold: modelData.accent
                  elide: Text.ElideRight
                  width: parent.width - Style.space(24) - mTrail.implicitWidth - Style.space(8)
                  anchors.verticalCenter: parent.verticalCenter
                }

                Text {
                  id: mTrail
                  textFormat: Text.PlainText
                  text: modelData.trailing
                  color: Qt.alpha(Commons.Color.popups.text, 0.50)
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption
                  anchors.verticalCenter: parent.verticalCenter
                }
              }

              MouseArea {
                id: mItemMouse
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: {
                  if (modelData.id === "settings") root.openUi("--settings")
                  else if (modelData.id === "barIcon") root.toggleColoredIcon()
                  else if (modelData.id === "shortcuts") root.activePanel = "help"
                  else if (modelData.id === "backups") {
                    root.showBackups = true
                    root.activePanel = "list"
                  } else if (modelData.id === "update") {
                    if (root.updateAvailable) root.runSelfUpdate()
                    else root.checkUpdate(true)
                  } else if (modelData.id === "deletePrev") {
                    root.confirmDeletePrevious = true
                  }
                }
              }
            }
          }

          Rectangle {
            width: parent.width
            height: 1
            color: Qt.alpha(Commons.Color.popups.text, 0.10)
          }

          Item {
            width: parent.width
            height: Style.space(26)

            Rectangle {
              anchors.left: parent.left
              anchors.leftMargin: Style.space(4)
              anchors.verticalCenter: parent.verticalCenter
              radius: Style.space(5)
              color: verLinkMouse.containsMouse ? Qt.alpha(Commons.Color.popups.text, 0.08) : "transparent"
              implicitWidth: verLinkText.implicitWidth + Style.space(10)
              implicitHeight: Style.space(22)

              Text {
                id: verLinkText
                anchors.centerIn: parent
                textFormat: Text.PlainText
                text: root.currentVersion !== ""
                  ? strings.t("menu.version").arg(root.currentVersion)
                  : strings.t("menu.versionNoVer")
                color: verLinkMouse.containsMouse
                  ? Commons.Color.popups.text
                  : Qt.alpha(Commons.Color.popups.text, 0.56)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
              }

              MouseArea {
                id: verLinkMouse
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: {
                  root.popupOpen = false
                  if (root.bar) root.bar.run("xdg-open 'https://github.com/cgranier/encore'")
                }
              }
            }

            Rectangle {
              anchors.right: parent.right
              anchors.rightMargin: Style.space(4)
              anchors.verticalCenter: parent.verticalCenter
              radius: Style.space(5)
              color: backLayoutsMouse.containsMouse ? Qt.alpha(Commons.Color.accent, 0.14) : "transparent"
              implicitWidth: backLayoutsText.implicitWidth + Style.space(10)
              implicitHeight: Style.space(22)

              Text {
                id: backLayoutsText
                anchors.centerIn: parent
                textFormat: Text.PlainText
                text: "← " + strings.t("action.backToLayouts")
                color: Commons.Color.accent
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
                font.bold: true
              }

              MouseArea {
                id: backLayoutsMouse
                anchors.fill: parent
                hoverEnabled: true
                cursorShape: Qt.PointingHandCursor
                onClicked: root.activePanel = "list"
              }
            }
          }
        }
      }

      // ── 3D. KEYBOARD SHORTCUTS HELP (?) ─────────────────────────────────
      Column {
        visible: root.activePanel === "help"
        width: parent.width
        spacing: Style.space(8)

        Item {
          width: parent.width
          height: helpTitle.implicitHeight

          Text {
            id: helpTitle
            anchors.left: parent.left
            anchors.verticalCenter: parent.verticalCenter
            textFormat: Text.PlainText
            text: strings.t("help.title")
            color: Commons.Color.popups.text
            font.family: Style.font.family
            font.pixelSize: Style.font.body
            font.bold: true
          }

          Text {
            anchors.right: parent.right
            anchors.verticalCenter: parent.verticalCenter
            textFormat: Text.PlainText
            text: "← " + strings.t("action.back")
            color: Commons.Color.accent
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
            font.bold: true

            MouseArea {
              anchors.fill: parent
              cursorShape: Qt.PointingHandCursor
              onClicked: root.activePanel = "list"
            }
          }
        }

        Column {
          width: parent.width
          spacing: Style.space(5)

          Repeater {
            model: [
              { k: "↑↓ / j k", d: strings.t("help.nav") },
              { k: "Enter", d: strings.t("help.restore") },
              { k: "S", d: strings.t("help.switch") },
              { k: "E", d: strings.t("help.emptyWs") },
              { k: "B", d: strings.t("help.switchBack") },
              { k: "A", d: strings.t("help.agent") },
              { k: "/", d: strings.t("help.filter") },
              { k: "?", d: strings.t("help.help") },
              { k: "Esc", d: strings.t("help.escape") }
            ]

            Item {
              required property var modelData
              width: parent.width
              height: Style.space(20)

              Text {
                anchors.left: parent.left
                anchors.verticalCenter: parent.verticalCenter
                textFormat: Text.PlainText
                text: modelData.d
                color: Qt.alpha(Commons.Color.popups.text, 0.78)
                font.family: Style.font.family
                font.pixelSize: Style.font.caption
              }

              Rectangle {
                anchors.right: parent.right
                anchors.verticalCenter: parent.verticalCenter
                radius: Style.space(4)
                color: Qt.alpha(Commons.Color.popups.text, 0.08)
                border.width: 1
                border.color: Qt.alpha(Commons.Color.popups.text, 0.18)
                implicitWidth: hkLbl.implicitWidth + Style.space(10)
                implicitHeight: Style.space(18)

                Text {
                  id: hkLbl
                  anchors.centerIn: parent
                  textFormat: Text.PlainText
                  text: modelData.k
                  color: Commons.Color.popups.text
                  font.family: Style.font.family
                  font.pixelSize: Style.font.caption
                }
              }
            }
          }
        }
      }

      // ── 4. UNBOXED FOOTER: + Save… · ✦ Agent · Open Encore ↗ ────────────
      Rectangle {
        width: parent.width
        height: 1
        color: Qt.alpha(Commons.Color.popups.text, 0.12)
      }

      Item {
        width: parent.width
        height: Style.space(28)

        // + Save…
        Rectangle {
          anchors.left: parent.left
          anchors.verticalCenter: parent.verticalCenter
          radius: Style.space(6)
          color: saveBtnMouse.containsMouse ? Qt.alpha(Commons.Color.popups.text, 0.08) : "transparent"
          implicitWidth: saveBtnText.implicitWidth + Style.space(12)
          implicitHeight: Style.space(26)

          Behavior on color {
            ColorAnimation { duration: root.hoverDuration; easing.type: Easing.OutCubic }
          }

          Text {
            id: saveBtnText
            anchors.centerIn: parent
            textFormat: Text.PlainText
            text: "+ " + strings.t("action.save")
            color: Commons.Color.popups.text
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
            font.bold: true
          }

          MouseArea {
            id: saveBtnMouse
            anchors.fill: parent
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            onClicked: {
              root.popupOpen = false
              if (root.bar) root.bar.run(root.menuCommand + " save")
            }
          }
        }

        // ✦ Agent
        Rectangle {
          anchors.centerIn: parent
          radius: Style.space(6)
          color: agentBtnMouse.containsMouse ? Qt.alpha(Commons.Color.accent, 0.16) : "transparent"
          implicitWidth: agentBtnText.implicitWidth + Style.space(14)
          implicitHeight: Style.space(26)

          Behavior on color {
            ColorAnimation { duration: root.hoverDuration; easing.type: Easing.OutCubic }
          }

          Text {
            id: agentBtnText
            anchors.centerIn: parent
            textFormat: Text.PlainText
            text: "✦ " + strings.t("action.agent")
            color: Commons.Color.accent
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
            font.bold: true
          }

          MouseArea {
            id: agentBtnMouse
            anchors.fill: parent
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            onClicked: root.runAgent()
          }
        }

        // Open Encore ↗
        Rectangle {
          anchors.right: parent.right
          anchors.verticalCenter: parent.verticalCenter
          radius: Style.space(6)
          color: openBtnMouse.containsMouse ? Qt.alpha(Commons.Color.popups.text, 0.08) : "transparent"
          implicitWidth: openBtnText.implicitWidth + Style.space(12)
          implicitHeight: Style.space(26)

          Behavior on color {
            ColorAnimation { duration: root.hoverDuration; easing.type: Easing.OutCubic }
          }

          Text {
            id: openBtnText
            anchors.centerIn: parent
            textFormat: Text.PlainText
            text: strings.t("action.openUi") + " ↗"
            color: Commons.Color.popups.text
            font.family: Style.font.family
            font.pixelSize: Style.font.caption
            font.bold: true
          }

          MouseArea {
            id: openBtnMouse
            anchors.fill: parent
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            onClicked: root.openUi("")
          }
        }
      }
    }

    // Floating inline toast card (overlays cleanly above footer without shifting layout)
    Rectangle {
      id: toastCard
      z: 20
      visible: root.toastText.length > 0
      anchors.left: parent.left
      anchors.right: parent.right
      anchors.bottom: parent.bottom
      anchors.bottomMargin: Style.space(38)
      radius: Style.space(7)
      color: Commons.Color.popups.background
      border.width: 1
      border.color: root.toastError
        ? Qt.alpha(Commons.Color.urgent, 0.55)
        : Qt.alpha(Commons.Color.accent, 0.45)
      clip: true
      implicitHeight: toastBodyText.implicitHeight + Style.space(16)

      Rectangle {
        anchors.left: parent.left
        anchors.top: parent.top
        anchors.bottom: parent.bottom
        width: Style.space(3)
        color: root.toastError ? Commons.Color.urgent : Commons.Color.accent
      }

      Text {
        id: toastBodyText
        anchors.left: parent.left
        anchors.right: toastCloseBtn.left
        anchors.verticalCenter: parent.verticalCenter
        anchors.leftMargin: Style.space(12)
        anchors.rightMargin: Style.space(6)
        textFormat: Text.PlainText
        text: root.toastText
        color: root.toastError ? Commons.Color.urgent : Commons.Color.popups.text
        font.family: Style.font.family
        font.pixelSize: Style.font.caption
        wrapMode: Text.Wrap
      }

      Rectangle {
        id: toastCloseBtn
        anchors.right: parent.right
        anchors.rightMargin: Style.space(6)
        anchors.verticalCenter: parent.verticalCenter
        width: Style.space(20)
        height: Style.space(20)
        radius: Style.space(4)
        color: toastCloseMouse.containsMouse ? Qt.alpha(Commons.Color.popups.text, 0.14) : "transparent"

        Text {
          anchors.centerIn: parent
          textFormat: Text.PlainText
          text: "×"
          color: toastCloseMouse.containsMouse
            ? Commons.Color.popups.text
            : Qt.alpha(Commons.Color.popups.text, 0.65)
          font.family: Style.font.family
          font.pixelSize: Style.font.caption
        }

        MouseArea {
          id: toastCloseMouse
          anchors.fill: parent
          hoverEnabled: true
          cursorShape: Qt.PointingHandCursor
          onClicked: root.clearToast()
        }
      }
    }
  }
}
