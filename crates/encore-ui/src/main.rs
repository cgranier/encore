//! Encore layout manager: a GPUI window with a Mission-Control-style workspace
//! overview strip, clean 2-line app cards with collapsible Edit drawers, live
//! session comparison, visual `config.toml` Settings, and streaming restore.
//! Colors follow the active Omarchy theme.

mod describe;
mod edit;
mod icons;
mod metrics;
mod report;
mod settings;
mod text_input;
mod theme;

use edit::Draft;
use encore::config::{Config, DEFAULT_NEVER_SIGNAL};
use encore::hypr::{self, Client};
use encore::model::{Layout, MonitorInfo, WindowEntry};
use encore::restore::RestoreEvent;
use encore::{capture, guard, new_window, restore, store};
use gpui::{
    actions, div, img, prelude::*, px, size, AnyElement, App, Application, Bounds, ClickEvent,
    Context, ElementId, Entity, FocusHandle, Focusable, FontWeight, KeyBinding, ObjectFit, Rgba,
    ScrollHandle, SharedString, Subscription, TitlebarOptions, Window, WindowBounds, WindowOptions,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::mpsc;
use std::time::{Duration, SystemTime};
use text_input::{InputEvent, TextInput};
use theme::{Theme, ThemeWatch};

actions!(
    manager,
    [
        SelectPrev,
        SelectNext,
        Refresh,
        SaveAction,
        RenameAction,
        DeleteAction,
        ToggleSettings,
        FocusFilter,
        EscapeAction,
        RestoreAction,
    ]
);

const MANAGER_CONTEXT: &str = "Manager";

fn bind_manager_keys(cx: &mut App) {
    let c = Some(MANAGER_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("up", SelectPrev, c),
        KeyBinding::new("down", SelectNext, c),
        KeyBinding::new("k", SelectPrev, c),
        KeyBinding::new("j", SelectNext, c),
        KeyBinding::new("ctrl-r", Refresh, c),
        KeyBinding::new("f5", Refresh, c),
        KeyBinding::new("ctrl-s", SaveAction, c),
        KeyBinding::new("f2", RenameAction, c),
        KeyBinding::new("delete", DeleteAction, c),
        KeyBinding::new("ctrl-,", ToggleSettings, c),
        KeyBinding::new("ctrl-f", FocusFilter, c),
        KeyBinding::new("/", FocusFilter, c),
        KeyBinding::new("escape", EscapeAction, c),
        KeyBinding::new("ctrl-enter", RestoreAction, c),
    ]);
}

/// Stable workspace grouping key that distinguishes Hyprland 0.57 special
/// workspaces (which arrive with `id == 0` and distinct `special:<name>` names)
/// from ordinary numbered workspaces (`id > 0`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct WsKey {
    id: i32,
    name: String,
}

impl WsKey {
    fn from_window(w: &WindowEntry) -> Self {
        if w.workspace_id > 0 {
            Self {
                id: w.workspace_id,
                name: String::new(),
            }
        } else {
            Self {
                id: w.workspace_id,
                name: w.workspace_name.trim().to_string(),
            }
        }
    }

    fn sort_rank(&self) -> (u8, i32, &str) {
        if self.id > 0 {
            (0, self.id, "")
        } else if is_special_ws(self.id, &self.name) {
            (2, self.id, self.name.as_str())
        } else {
            (1, self.id, self.name.as_str())
        }
    }
}

impl Ord for WsKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.sort_rank().cmp(&other.sort_rank())
    }
}

impl PartialOrd for WsKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

fn elide_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn is_auto_kind(name: &str) -> bool {
    edit::auto_layout(name).is_some() || name == "last-skipped"
}

fn is_special_ws(id: i32, name: &str) -> bool {
    (-99..=-2).contains(&id) || (id == 0 && encore::capture::is_special_workspace(name.trim()))
}

#[cfg(test)]
fn special_ws_label(name: &str) -> String {
    let trimmed = name.trim();
    let stripped = trimmed.strip_prefix("special:").unwrap_or(trimmed).trim();
    if stripped.is_empty() {
        "special".to_string()
    } else {
        stripped.to_string()
    }
}

#[cfg(test)]
fn ws_short_label(id: i32, name: &str) -> String {
    if is_special_ws(id, name) {
        format!("S:{}", special_ws_label(name))
    } else if id <= 0 && !name.trim().is_empty() {
        name.trim().to_string()
    } else {
        format!("WS {id}")
    }
}

#[cfg(test)]
fn ws_header_label(id: i32, name: &str) -> String {
    if is_special_ws(id, name) {
        format!("SPECIAL · {}", special_ws_label(name))
    } else if id <= 0 && !name.trim().is_empty() {
        format!("NAMED · {}", name.trim())
    } else {
        format!("WORKSPACE {id}")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    Layouts,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewStyle {
    Grid,
    List,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    Health,
    Behavior,
    Apps,
    Advanced,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConfigList {
    RelaunchForeground,
    IgnoreClasses,
    IgnoreTitles,
    TerminalClasses,
    CaptureEnv,
    NeverSignal,
    BusyCommands,
}

/// What the last restore from this window did.
struct LastRestore {
    layout: String,
    at: String,
    result: Result<Vec<report::Section>, String>,
    outcomes: Vec<encore::restore::WindowOutcome>,
    pending_tx: Option<encore::restore::RestoreTransactionStatus>,
}

/// Payload carried when dragging a minimap tile onto another workspace card.
#[derive(Clone)]
struct DraggedTile {
    layout: String,
    window_idx: usize,
    label: String,
    bg: Rgba,
    border: Rgba,
    fg: Rgba,
}

struct DragGhost {
    label: String,
    bg: Rgba,
    border: Rgba,
    fg: Rgba,
}

impl Render for DragGhost {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_3()
            .py_1()
            .rounded_md()
            .bg(self.bg)
            .border_1()
            .border_color(self.border)
            .text_xs()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(self.fg)
            .child(format!("󰆾 {}", self.label))
    }
}

/// What operation `run_layout_op` executes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LayoutOp {
    Restore,
    Switch,
    OpenEmptyWs,
}

/// What the text field is editing.
#[derive(Clone, PartialEq, Eq)]
enum Editing {
    Command { layout: String, index: usize },
    HookEnter { layout: String },
    HookLeave { layout: String },
    Rename { layout: String },
    SaveAs,
    Filter,
    ConfigAdd(ConfigList),
}

struct Manager {
    theme: Theme,
    theme_watch: ThemeWatch,
    icon_catalog: icons::IconCatalog,
    view: ViewMode,
    view_style: ViewStyle,
    backups_expanded: bool,
    header_menu_open: bool,
    restore_options_open: bool,
    inspector_expanded: bool,
    layouts: Vec<Layout>,
    selected: usize,
    /// Optional workspace filter toggled by clicking a card in the Hero strip.
    selected_workspace: Option<WsKey>,
    sidebar_scroll: ScrollHandle,
    active_restored: Option<String>,
    watcher_running: bool,
    live_clients: Vec<Client>,
    live_monitors: Vec<String>,
    layouts_mtime: Option<SystemTime>,
    filter_query: String,
    status: SharedString,
    status_ok: bool,
    restoring: bool,
    restore_progress: Option<String>,
    restore_all: bool,
    restore_arrange: bool,
    config: Config,
    config_dirty: bool,
    config_error: Option<String>,
    settings_tab: SettingsTab,
    doctor_report: Option<encore::doctor::DoctorReport>,
    doctor_loading: bool,
    update_info: Option<encore::update::UpdateInfo>,
    update_checking: bool,
    drafts: HashMap<String, Draft>,
    input: Entity<TextInput>,
    editing: Option<Editing>,
    confirm_delete: Option<String>,
    confirm_switch: Option<String>,
    confirm_switch_busy: Vec<encore::busy::BusyItem>,
    confirm_save_overwrite: Option<String>,
    save_current_ws_only: bool,
    confirm_prune: bool,
    close_warned: bool,
    /// Rows with expanded command preview.
    expanded: HashSet<(String, usize)>,
    /// Rows with the collapsible `Edit ▾` inspector drawer open.
    inspecting: HashSet<(String, usize)>,
    /// Row highlighted by clicking a tile in the hero minimap.
    highlighted: Option<(String, usize)>,
    last_restore: Option<LastRestore>,
    focus: FocusHandle,
    _input_events: Subscription,
}

impl Manager {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut theme_watch = ThemeWatch::default();
        let theme = theme_watch
            .check(theme::read_source())
            .unwrap_or_else(Theme::fallback);
        Self::follow_environment(cx);
        let input = cx.new(|cx| TextInput::new(theme.input_colors(), cx));
        let sub = cx.subscribe_in(
            &input,
            window,
            |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::Change => this.on_input_changed(cx),
                InputEvent::Submit => this.submit_input(window, cx),
                InputEvent::Cancel => this.cancel_edit(window, cx),
            },
        );
        let (config, config_error) = match Config::load() {
            Ok(c) => (c, None),
            Err(e) => (Config::default(), Some(format!("{e:#}"))),
        };
        let mut m = Self {
            theme,
            theme_watch,
            icon_catalog: icons::IconCatalog::load(),
            view: ViewMode::Layouts,
            view_style: ViewStyle::Grid,
            backups_expanded: false,
            header_menu_open: false,
            restore_options_open: false,
            inspector_expanded: false,
            layouts: Vec::new(),
            selected: 0,
            selected_workspace: None,
            sidebar_scroll: ScrollHandle::new(),
            active_restored: None,
            watcher_running: false,
            live_clients: Vec::new(),
            live_monitors: Vec::new(),
            layouts_mtime: None,
            filter_query: String::new(),
            status: "".into(),
            status_ok: true,
            restoring: false,
            restore_progress: None,
            restore_all: false,
            restore_arrange: true,
            config,
            config_dirty: false,
            config_error,
            settings_tab: SettingsTab::Health,
            doctor_report: None,
            doctor_loading: false,
            update_info: Some(encore::update::cached_status()),
            update_checking: false,
            drafts: HashMap::new(),
            input,
            editing: None,
            confirm_delete: None,
            confirm_switch: None,
            confirm_switch_busy: Vec::new(),
            confirm_save_overwrite: None,
            save_current_ws_only: false,
            confirm_prune: false,
            close_warned: false,
            expanded: HashSet::new(),
            inspecting: HashSet::new(),
            highlighted: None,
            last_restore: None,
            focus: cx.focus_handle(),
            _input_events: sub,
        };
        m.refresh_live_state();
        m.load_layouts();
        m
    }

    fn refresh_live_state(&mut self) {
        self.active_restored = store::restored();
        self.watcher_running = guard::watcher_running();
        if let Ok(clients) = hypr::clients() {
            self.live_clients = clients;
        }
        if let Ok(mons) = hypr::monitors() {
            self.live_monitors = mons.into_iter().map(|m| m.name).collect();
        }
        self.layouts_mtime = std::fs::metadata(store::layouts_dir())
            .and_then(|m| m.modified())
            .ok();
    }

    fn load_layouts(&mut self) {
        let prev_name = self.selected_name();
        match store::list() {
            Ok(layouts) => {
                self.layouts = layouts;
                if let Some(name) = prev_name {
                    if let Some(i) = self.layouts.iter().position(|l| l.name == name) {
                        self.selected = i;
                    } else {
                        self.selected = self.selected.min(self.layouts.len().saturating_sub(1));
                    }
                } else {
                    // On initial open, land on `last` (Latest autosave) first,
                    // falling back to the active restored layout or first entry.
                    let preferred = self
                        .layouts
                        .iter()
                        .position(|l| l.name == store::AUTO)
                        .or_else(|| {
                            self.active_restored
                                .as_deref()
                                .and_then(|n| self.layouts.iter().position(|l| l.name == n))
                        })
                        .unwrap_or(0);
                    self.selected = preferred.min(self.layouts.len().saturating_sub(1));
                }
                self.set_status(
                    format!(
                        "{} layout(s) in {}",
                        self.layouts.len(),
                        shorten_home(&store::layouts_dir().display().to_string())
                    ),
                    true,
                );
                let open = match &self.editing {
                    Some(Editing::Command { layout, .. }) => Some(layout.clone()),
                    _ => None,
                };
                self.drafts
                    .retain(|n, d| d.is_dirty() || open.as_ref() == Some(n));
                let gone: Vec<String> = self
                    .drafts
                    .keys()
                    .filter(|n| !self.layouts.iter().any(|l| &l.name == *n))
                    .cloned()
                    .collect();
                for n in &gone {
                    self.drafts.remove(n);
                }
                if !gone.is_empty() {
                    self.set_status(
                        format!(
                            "unsaved edits dropped: {} no longer exist(s) on disk",
                            gone.join(", ")
                        ),
                        false,
                    );
                }
            }
            Err(e) => self.set_status(format!("could not list layouts: {e:#}"), false),
        }
    }

    fn set_status(&mut self, text: impl Into<SharedString>, ok: bool) {
        self.status = text.into();
        self.status_ok = ok;
    }

    fn layout_matches_filter(l: &Layout, query_lower: &str) -> bool {
        query_lower.is_empty()
            || l.name.to_ascii_lowercase().contains(query_lower)
            || l.windows.iter().any(|w| {
                w.class.to_ascii_lowercase().contains(query_lower)
                    || w.title.to_ascii_lowercase().contains(query_lower)
            })
    }

    /// Layout indices in the exact visual order rendered in the sidebar
    /// (Session [last, previous, backups when expanded] → Saved → Monitor Profiles),
    /// filtered by `filter_query`.
    fn visible_layout_indices(&self) -> Vec<usize> {
        let query = self.filter_query.trim().to_ascii_lowercase();
        let matching: Vec<(usize, &Layout)> = self
            .layouts
            .iter()
            .enumerate()
            .filter(|(_, l)| Self::layout_matches_filter(l, &query))
            .collect();
        let show_backups = self.backups_expanded || !query.is_empty();
        let mut out = Vec::with_capacity(matching.len());
        // 1. Session: Latest autosave (`last`), Previous (`previous`), then backups if expanded.
        for &(i, l) in &matching {
            if l.name == store::AUTO {
                out.push(i);
            }
        }
        for &(i, l) in &matching {
            if l.name == store::PREVIOUS {
                out.push(i);
            }
        }
        if show_backups {
            for &(i, l) in &matching {
                if metrics::is_backup_name(&l.name) || l.name == "last-skipped" {
                    out.push(i);
                }
            }
        }
        // 2. Saved layouts
        for &(i, l) in &matching {
            if !is_auto_kind(&l.name) && !store::is_profile_layout(&l.name) {
                out.push(i);
            }
        }
        // 3. Monitor profiles
        for &(i, l) in &matching {
            if store::is_profile_layout(&l.name) {
                out.push(i);
            }
        }
        out
    }

    /// Currently selected layout index if visible under the active filter.
    /// Returns `None` when the filter hides all layouts (or the selected one),
    /// ensuring Delete, Rename, Switch, and Restore never act on a hidden layout.
    fn visible_selected(&self) -> Option<usize> {
        if self.selected >= self.layouts.len() {
            return None;
        }
        let query = self.filter_query.trim().to_ascii_lowercase();
        if query.is_empty() || Self::layout_matches_filter(&self.layouts[self.selected], &query) {
            Some(self.selected)
        } else {
            None
        }
    }

    /// Keep `self.selected` pointing at a visible layout whenever a filter
    /// changes and at least one layout matches.
    fn sync_selection_to_filter(&mut self) {
        let visible = self.visible_layout_indices();
        if !visible.is_empty() && !visible.contains(&self.selected) {
            self.selected = visible[0];
            self.selected_workspace = None;
            self.highlighted = None;
            self.inspector_expanded = false;
        }
    }

    /// Direct child index inside the `#layout-list` scroll container for layout
    /// `target`, accounting for section header and Backups toggle children.
    fn sidebar_child_index(&self, target: usize) -> Option<usize> {
        let query = self.filter_query.trim().to_ascii_lowercase();
        let matching: Vec<(usize, &Layout)> = self
            .layouts
            .iter()
            .enumerate()
            .filter(|(_, l)| Self::layout_matches_filter(l, &query))
            .collect();
        let show_backups = self.backups_expanded || !query.is_empty();
        let mut child_idx = 0usize;

        let session_primary: Vec<usize> = matching
            .iter()
            .filter(|(_, l)| l.name == store::AUTO || l.name == store::PREVIOUS)
            .map(|(i, _)| *i)
            .collect();
        let backups: Vec<usize> = matching
            .iter()
            .filter(|(_, l)| metrics::is_backup_name(&l.name) || l.name == "last-skipped")
            .map(|(i, _)| *i)
            .collect();
        let saved: Vec<usize> = matching
            .iter()
            .filter(|(_, l)| !is_auto_kind(&l.name) && !store::is_profile_layout(&l.name))
            .map(|(i, _)| *i)
            .collect();
        let profiles: Vec<usize> = matching
            .iter()
            .filter(|(_, l)| store::is_profile_layout(&l.name))
            .map(|(i, _)| *i)
            .collect();

        if !session_primary.is_empty() || !backups.is_empty() {
            child_idx += 1; // SESSION header
            for idx in session_primary {
                if idx == target {
                    return Some(child_idx);
                }
                child_idx += 1;
            }
            if !backups.is_empty() {
                child_idx += 1; // Backups toggle row
                if show_backups {
                    for idx in backups {
                        if idx == target {
                            return Some(child_idx);
                        }
                        child_idx += 1;
                    }
                }
            }
        }
        // SAVED LAYOUTS section header is always rendered (hosts the `+` save button).
        child_idx += 1;
        for idx in saved {
            if idx == target {
                return Some(child_idx);
            }
            child_idx += 1;
        }
        if !profiles.is_empty() {
            child_idx += 1; // MONITOR PROFILES header
            for idx in profiles {
                if idx == target {
                    return Some(child_idx);
                }
                child_idx += 1;
            }
        }
        None
    }

    fn selected_name(&self) -> Option<String> {
        let i = self.visible_selected()?;
        self.layouts.get(i).map(|l| l.name.clone())
    }

    fn current(&self) -> Option<&Layout> {
        let i = self.visible_selected()?;
        let l = self.layouts.get(i)?;
        Some(self.drafts.get(&l.name).map_or(l, |d| &d.edited))
    }

    fn current_draft(&self) -> Option<&Draft> {
        self.drafts.get(&self.selected_name()?)
    }

    fn dirty(&self, name: &str) -> bool {
        self.drafts.get(name).is_some_and(Draft::is_dirty)
    }

    fn any_dirty(&self) -> bool {
        self.drafts.values().any(Draft::is_dirty) || self.config_dirty
    }

    fn draft_mut(&mut self) -> Option<&mut Draft> {
        let i = self.visible_selected()?;
        let l = self.layouts.get(i)?;
        if edit::auto_layout(&l.name).is_some() {
            return None;
        }
        let name = l.name.clone();
        let l = l.clone();
        self.close_warned = false;
        Some(self.drafts.entry(name).or_insert_with(|| Draft::new(l)))
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.check_theme(cx);
        self.icon_catalog = icons::IconCatalog::load();
        self.load_layouts();
        self.refresh_live_state();
        if !self.config_dirty {
            match Config::load() {
                Ok(c) => {
                    self.config = c;
                    self.config_error = None;
                }
                Err(e) => self.config_error = Some(format!("{e:#}")),
            }
        }
        cx.notify();
    }

    fn check_theme(&mut self, cx: &mut Context<Self>) {
        let Some(theme) = self.theme_watch.check(theme::read_source()) else {
            return;
        };
        self.theme = theme;
        self.icon_catalog = icons::IconCatalog::load();
        let colors = theme.input_colors();
        self.input.update(cx, |i, cx| {
            i.colors = colors;
            cx.notify();
        });
        cx.notify();
    }

    fn poll_environment(&mut self, cx: &mut Context<Self>) {
        self.check_theme(cx);
        let new_restored = store::restored();
        let new_watcher = guard::watcher_running();
        let new_mtime = std::fs::metadata(store::layouts_dir())
            .and_then(|m| m.modified())
            .ok();
        let mut changed =
            new_restored != self.active_restored || new_watcher != self.watcher_running;
        self.active_restored = new_restored;
        self.watcher_running = new_watcher;
        if new_mtime != self.layouts_mtime {
            self.layouts_mtime = new_mtime;
            self.load_layouts();
            changed = true;
        }
        if let Ok(clients) = hypr::clients() {
            if clients.len() != self.live_clients.len()
                || clients
                    .iter()
                    .zip(&self.live_clients)
                    .any(|(a, b)| a.address != b.address || a.workspace.id != b.workspace.id)
            {
                self.live_clients = clients;
                changed = true;
            }
        }
        if let Ok(mons) = hypr::monitors() {
            let names: Vec<String> = mons.into_iter().map(|m| m.name).collect();
            if names != self.live_monitors {
                self.live_monitors = names;
                changed = true;
            }
        }
        if changed {
            cx.notify();
        }
    }

    fn follow_environment(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(theme::POLL).await;
            if this.update(cx, |m, cx| m.poll_environment(cx)).is_err() {
                break;
            }
        })
        .detach();
    }

    fn select(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected != i || self.view != ViewMode::Layouts {
            self.close_editor(window, cx);
            self.confirm_delete = None;
            self.confirm_switch = None;
            self.confirm_switch_busy.clear();
            self.confirm_save_overwrite = None;
            self.confirm_prune = false;
            self.selected_workspace = None;
            self.highlighted = None;
        }
        self.view = ViewMode::Layouts;
        self.selected = i;
        if let Some(child_idx) = self.sidebar_child_index(i) {
            self.sidebar_scroll.scroll_to_item(child_idx);
        }
        cx.notify();
    }

    fn start_save_snapshot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let default_name = format!("saved-{}", chrono::Local::now().format("%Y%m%d-%H%M%S"));
        self.open_editor(
            Editing::SaveAs,
            default_name,
            "layout name (letters, digits, - and _)",
            window,
            cx,
        );
    }

    fn save_snapshot_named(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let name = text.trim();
        if let Err(e) = store::validate(name) {
            self.set_status(format!("invalid name: {e:#}"), false);
            cx.notify();
            return;
        }
        if edit::auto_layout(name).is_some() {
            self.set_status(
                format!("`{name}` is managed automatically by Encore; choose a different name"),
                false,
            );
            cx.notify();
            return;
        }
        if self.layouts.iter().any(|l| l.name == name) {
            self.confirm_save_overwrite = Some(name.to_string());
            self.close_editor(window, cx);
            cx.notify();
            return;
        }
        self.write_snapshot_named(name, Some(window), cx);
    }

    fn confirm_save_overwrite_now(&mut self, cx: &mut Context<Self>) {
        let Some(name) = self.confirm_save_overwrite.take() else {
            return;
        };
        self.write_snapshot_named(&name, None, cx);
    }

    fn write_snapshot_named(
        &mut self,
        name: &str,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let ws_only = self.save_current_ws_only;
        let snapshot_res = if ws_only {
            capture::snapshot_workspace(name, None, &self.config)
        } else {
            capture::snapshot(name)
        };
        let saved = snapshot_res.and_then(|mut l| {
            if let Ok(prev) = store::load(name) {
                encore::model::carry_over_edits(&prev, &mut l);
            }
            store::save(&l)
        });
        match saved {
            Ok(_) => {
                self.drafts.remove(name);
                self.confirm_save_overwrite = None;
                if let Some(window) = window {
                    self.close_editor(window, cx);
                }
                self.load_layouts();
                self.refresh_live_state();
                self.select_name(name);
                self.view = ViewMode::Layouts;
                self.selected_workspace = None;
                self.set_status(
                    if ws_only {
                        format!("saved workspace template `{name}`")
                    } else {
                        format!("saved `{name}`")
                    },
                    true,
                );
            }
            Err(e) => self.set_status(format!("save failed: {e:#}"), false),
        }
        cx.notify();
    }

    fn update_selected_from_live(&mut self, cx: &mut Context<Self>) {
        let Some(name) = self.selected_name() else {
            return;
        };
        if edit::auto_layout(&name).is_some() {
            return;
        }
        let prev = store::load(&name)
            .ok()
            .or_else(|| self.layouts.iter().find(|l| l.name == name).cloned());
        let saved = capture::snapshot(&name).and_then(|mut l| {
            if let Some(prev) = &prev {
                encore::model::carry_over_edits(prev, &mut l);
            }
            store::save(&l)
        });
        match saved {
            Ok(_) => {
                self.drafts.remove(&name);
                self.load_layouts();
                self.refresh_live_state();
                self.set_status(format!("updated `{name}` from live session"), true);
            }
            Err(e) => self.set_status(format!("update failed: {e:#}"), false),
        }
        cx.notify();
    }

    fn toggle_expanded(&mut self, i: usize, cx: &mut Context<Self>) {
        if let Some(name) = self.selected_name() {
            let key = (name, i);
            if !self.expanded.remove(&key) {
                self.expanded.insert(key);
            }
        }
        cx.notify();
    }

    fn toggle_inspect(&mut self, i: usize, cx: &mut Context<Self>) {
        if let Some(name) = self.selected_name() {
            let key = (name, i);
            if !self.inspecting.remove(&key) {
                self.inspecting.insert(key);
            }
        }
        cx.notify();
    }

    fn toggle_workspace_filter(&mut self, ws: WsKey, cx: &mut Context<Self>) {
        if self.selected_workspace.as_ref() == Some(&ws) {
            self.selected_workspace = None;
        } else {
            self.selected_workspace = Some(ws);
        }
        cx.notify();
    }

    fn toggle_disabled(&mut self, i: usize, cx: &mut Context<Self>) {
        if let Some(d) = self.draft_mut() {
            if let Some(w) = d.edited.windows.get(i) {
                let on = !w.disabled;
                d.set_disabled(i, on);
            }
        }
        cx.notify();
    }

    fn shift_window_workspace(&mut self, i: usize, delta: i32, cx: &mut Context<Self>) {
        if let Some(d) = self.draft_mut() {
            d.shift_workspace(i, delta);
        }
        cx.notify();
    }

    fn toggle_window_floating(&mut self, i: usize, cx: &mut Context<Self>) {
        if let Some(d) = self.draft_mut() {
            d.toggle_floating(i);
        }
        cx.notify();
    }

    fn toggle_window_pinned(&mut self, i: usize, cx: &mut Context<Self>) {
        if let Some(d) = self.draft_mut() {
            d.toggle_pinned(i);
        }
        cx.notify();
    }

    fn cycle_window_fullscreen(&mut self, i: usize, cx: &mut Context<Self>) {
        if let Some(d) = self.draft_mut() {
            d.cycle_fullscreen(i);
        }
        cx.notify();
    }

    fn toggle_window_relaunch_fg(&mut self, i: usize, cx: &mut Context<Self>) {
        if let Some(d) = self.draft_mut() {
            d.toggle_relaunch_foreground(i);
        }
        cx.notify();
    }

    fn toggle_window_desktop_relaunch(&mut self, i: usize, cx: &mut Context<Self>) {
        if let Some(d) = self.draft_mut() {
            d.toggle_desktop_relaunch(i);
        }
        cx.notify();
    }

    fn remove_window(&mut self, i: usize, cx: &mut Context<Self>) {
        if let Some(d) = self.draft_mut() {
            d.remove_window(i);
        }
        cx.notify();
    }

    fn add_live_client(&mut self, client_idx: usize, cx: &mut Context<Self>) {
        let Some(c) = self.live_clients.get(client_idx).cloned() else {
            return;
        };
        let snap = match capture::snapshot_with("_live", &self.config) {
            Ok(s) => s,
            Err(e) => {
                self.set_status(format!("could not capture window: {e:#}"), false);
                cx.notify();
                return;
            }
        };
        let found = snap.windows.into_iter().find(|w| {
            w.pid == c.pid && w.class == c.class && w.workspace_id == c.workspace.id && w.at == c.at
        });
        let Some(entry) = found else {
            self.set_status(format!("window `{}` is no longer open", c.class), false);
            cx.notify();
            return;
        };
        let cls = entry.class.clone();
        if let Some(d) = self.draft_mut() {
            d.add_window(entry);
            self.set_status(
                format!("added `{cls}` to draft (click Save edits to write)"),
                true,
            );
        }
        cx.notify();
    }

    fn select_minimap_window(&mut self, _ws: WsKey, i: usize, cx: &mut Context<Self>) {
        if let Some(name) = self.selected_name() {
            let key = (name, i);
            if self.highlighted.as_ref() == Some(&key) {
                self.highlighted = None;
                self.inspector_expanded = false;
            } else {
                self.highlighted = Some(key);
                self.header_menu_open = false;
                self.restore_options_open = false;
            }
        }
        cx.notify();
    }

    fn always_relaunch_program(&mut self, prog: String, cx: &mut Context<Self>) {
        if !self.config.relaunch_foreground.contains(&prog) {
            self.config.relaunch_foreground.push(prog.clone());
            match self.config.save() {
                Ok(()) => {
                    self.config_dirty = false;
                    self.config_error = None;
                    self.set_status(
                        format!("added `{prog}` to relaunch_foreground in config.toml"),
                        true,
                    );
                }
                Err(e) => {
                    self.config_dirty = true;
                    self.set_status(format!("saving config failed: {e:#}"), false);
                }
            }
        }
        cx.notify();
    }

    fn start_edit_command(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = self.draft_mut() else {
            return;
        };
        let Some(w) = d.edited.windows.get(i) else {
            return;
        };
        let text = w
            .launch
            .command
            .clone()
            .or_else(|| edit::recorded_command(w))
            .unwrap_or_default();
        let layout = d.edited.name.clone();
        self.inspecting.insert((layout.clone(), i));
        self.open_editor(
            Editing::Command { layout, index: i },
            text,
            "shell command (empty: no override)",
            window,
            cx,
        );
    }

    fn start_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_editor(
            Editing::Filter,
            self.filter_query.clone(),
            "filter layouts or windows…",
            window,
            cx,
        );
    }

    fn start_config_add(&mut self, list: ConfigList, window: &mut Window, cx: &mut Context<Self>) {
        let placeholder = match list {
            ConfigList::RelaunchForeground => "program name (e.g. nvim, btop)",
            ConfigList::IgnoreClasses => "window class or prefix* (e.g. WebcamOverlay-*)",
            ConfigList::IgnoreTitles => "window title or prefix* (e.g. Picture-in-Picture)",
            ConfigList::TerminalClasses => "terminal class or prefix*",
            ConfigList::CaptureEnv => "environment variable name (e.g. NVIM_APPNAME)",
            ConfigList::NeverSignal => "class or binary pattern (e.g. blender*)",
            ConfigList::BusyCommands => "command name or prefix* (e.g. my-deploy*)",
        };
        self.open_editor(
            Editing::ConfigAdd(list),
            String::new(),
            placeholder,
            window,
            cx,
        );
    }

    fn open_editor(
        &mut self,
        what: Editing,
        text: String,
        placeholder: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editing = Some(what);
        self.confirm_delete = None;
        self.confirm_save_overwrite = None;
        self.confirm_prune = false;
        self.input
            .update(cx, |input, cx| input.set(text, placeholder, cx));
        window.focus(&self.input.focus_handle(cx));
        cx.notify();
    }

    fn on_input_changed(&mut self, cx: &mut Context<Self>) {
        if matches!(self.editing, Some(Editing::Filter)) {
            let text = self.input.read(cx).text().trim().to_string();
            if self.filter_query != text {
                self.filter_query = text;
                self.sync_selection_to_filter();
                cx.notify();
            }
        }
    }

    fn submit_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.input.read(cx).text().to_string();
        match self.editing.clone() {
            Some(Editing::Command { layout, index }) => {
                if let Some(d) = self.drafts.get_mut(&layout) {
                    d.set_command(index, &text);
                }
                self.close_editor(window, cx);
            }
            Some(Editing::HookEnter { layout }) => {
                if let Some(d) = self.drafts.get_mut(&layout) {
                    d.set_on_enter(&text);
                }
                self.close_editor(window, cx);
            }
            Some(Editing::HookLeave { layout }) => {
                if let Some(d) = self.drafts.get_mut(&layout) {
                    d.set_on_leave(&text);
                }
                self.close_editor(window, cx);
            }
            Some(Editing::Rename { layout }) => self.rename(&layout, &text, window, cx),
            Some(Editing::SaveAs) => self.save_snapshot_named(&text, window, cx),
            Some(Editing::Filter) => {
                self.filter_query = text.trim().to_string();
                self.sync_selection_to_filter();
                self.close_editor(window, cx);
            }
            Some(Editing::ConfigAdd(list)) => {
                let item = text.trim().to_string();
                if !item.is_empty() {
                    self.add_config_list_item(list, item);
                }
                self.close_editor(window, cx);
            }
            None => {}
        }
    }

    fn add_config_list_item(&mut self, list: ConfigList, item: String) {
        let target = match list {
            ConfigList::RelaunchForeground => &mut self.config.relaunch_foreground,
            ConfigList::IgnoreClasses => &mut self.config.ignore_classes,
            ConfigList::IgnoreTitles => &mut self.config.ignore_titles,
            ConfigList::TerminalClasses => &mut self.config.terminal_classes,
            ConfigList::CaptureEnv => &mut self.config.capture_env,
            ConfigList::NeverSignal => &mut self.config.never_signal,
            ConfigList::BusyCommands => &mut self.config.busy_commands,
        };
        if !target.contains(&item) {
            target.push(item);
            self.config_dirty = true;
            self.close_warned = false;
        }
    }

    fn remove_config_list_item(&mut self, list: ConfigList, idx: usize, cx: &mut Context<Self>) {
        let target = match list {
            ConfigList::RelaunchForeground => &mut self.config.relaunch_foreground,
            ConfigList::IgnoreClasses => &mut self.config.ignore_classes,
            ConfigList::IgnoreTitles => &mut self.config.ignore_titles,
            ConfigList::TerminalClasses => &mut self.config.terminal_classes,
            ConfigList::CaptureEnv => &mut self.config.capture_env,
            ConfigList::NeverSignal => &mut self.config.never_signal,
            ConfigList::BusyCommands => &mut self.config.busy_commands,
        };
        if idx < target.len() {
            target.remove(idx);
            self.config_dirty = true;
            self.close_warned = false;
        }
        cx.notify();
    }

    fn toggle_builtin_never_signal(&mut self, pat: &'static str, cx: &mut Context<Self>) {
        if let Some(pos) = self.config.signal_anyway.iter().position(|p| p == pat) {
            self.config.signal_anyway.remove(pos);
        } else {
            self.config.signal_anyway.push(pat.to_string());
        }
        self.config_dirty = true;
        self.close_warned = false;
        cx.notify();
    }

    fn save_config(&mut self, cx: &mut Context<Self>) {
        match self.config.save() {
            Ok(()) => {
                self.config_dirty = false;
                self.config_error = None;
                self.set_status(
                    format!(
                        "saved settings to {}",
                        encore::config::config_path().display()
                    ),
                    true,
                );
            }
            Err(e) => self.set_status(format!("saving settings failed: {e:#}"), false),
        }
        cx.notify();
    }

    fn reset_config_defaults(&mut self, cx: &mut Context<Self>) {
        self.config = Config::default();
        self.config_dirty = true;
        self.close_warned = false;
        self.set_status(
            "reset settings to defaults (click Save settings to write)",
            true,
        );
        cx.notify();
    }

    fn discard_config_changes(&mut self, cx: &mut Context<Self>) {
        match Config::load() {
            Ok(c) => {
                self.config = c;
                self.config_dirty = false;
                self.config_error = None;
                self.set_status("discarded unsaved settings changes", true);
            }
            Err(e) => {
                self.config = Config::default();
                self.config_dirty = false;
                self.config_error = Some(format!("{e:#}"));
            }
        }
        cx.notify();
    }

    fn toggle_ignore_class(&mut self, class_name: String, cx: &mut Context<Self>) {
        if let Some(pos) = self
            .config
            .ignore_classes
            .iter()
            .position(|c| c == &class_name)
        {
            self.config.ignore_classes.remove(pos);
        } else {
            self.config.ignore_classes.push(class_name);
        }
        self.config_dirty = true;
        self.close_warned = false;
        cx.notify();
    }

    fn refresh_diagnostics(&mut self, cx: &mut Context<Self>) {
        if self.doctor_loading {
            return;
        }
        self.doctor_loading = true;
        cx.notify();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(encore::doctor::run());
        });
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(80))
                .await;
            if let Ok(rep) = rx.try_recv() {
                let _ = this.update(cx, |m, cx| {
                    m.doctor_report = Some(rep);
                    m.doctor_loading = false;
                    cx.notify();
                });
                break;
            }
        })
        .detach();
    }

    fn run_doctor_fix(&mut self, cx: &mut Context<Self>) {
        if self.doctor_loading {
            return;
        }
        self.doctor_loading = true;
        self.set_status("Running automatic repairs…", true);
        cx.notify();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(encore::doctor::fix());
        });
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
            if let Ok(res) = rx.try_recv() {
                let _ = this.update(cx, |m, cx| {
                    let applied = res.actions.iter().filter(|a| a.applied).count();
                    let skipped = res.actions.len().saturating_sub(applied);
                    m.doctor_report = Some(res.report);
                    m.doctor_loading = false;
                    m.refresh_live_state();
                    m.load_layouts();
                    if applied > 0 && skipped == 0 {
                        m.set_status(format!("Applied {applied} automatic repair(s)"), true);
                    } else if applied > 0 {
                        m.set_status(
                            format!("Applied {applied} repair(s); {skipped} need manual step"),
                            true,
                        );
                    } else if skipped > 0 {
                        let first = res
                            .actions
                            .iter()
                            .find(|a| !a.applied)
                            .map(|a| a.detail.as_str())
                            .unwrap_or("see diagnostics");
                        m.set_status(format!("Skipped repair: {first}"), false);
                    } else {
                        m.set_status("All checks healthy — no repairs needed", true);
                    }
                    cx.notify();
                });
                break;
            }
        })
        .detach();
    }

    fn check_updates_async(&mut self, force: bool, cx: &mut Context<Self>) {
        if self.update_checking {
            return;
        }
        self.update_checking = true;
        cx.notify();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(encore::update::check_update(force));
        });
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(80))
                .await;
            if let Ok(info) = rx.try_recv() {
                let _ = this.update(cx, |m, cx| {
                    m.update_info = Some(info);
                    m.update_checking = false;
                    cx.notify();
                });
                break;
            }
        })
        .detach();
    }

    fn launch_agent_helper(&mut self, custom_prompt: Option<&str>, cx: &mut Context<Self>) {
        match encore::update::launch_agent(custom_prompt) {
            Ok(()) => self.set_status("launched your default coding agent with the Encore skill", true),
            Err(e) => self.set_status(format!("could not launch agent: {e:#}"), false),
        }
        cx.notify();
    }

    fn restart_watcher_service(&mut self, cx: &mut Context<Self>) {
        self.set_status("restarting encore-watch.service…", true);
        cx.notify();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let ok = std::process::Command::new("systemctl")
                .args(["--user", "restart", "encore-watch.service"])
                .status()
                .is_ok_and(|s| s.success());
            let _ = tx.send(ok);
        });
        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(120))
                .await;
            if let Ok(ok) = rx.try_recv() {
                let _ = this.update(cx, |m, cx| {
                    m.refresh_live_state();
                    m.refresh_diagnostics(cx);
                    m.set_status(
                        if ok {
                            "restarted encore-watch.service"
                        } else {
                            "could not restart encore-watch.service"
                        },
                        ok,
                    );
                    cx.notify();
                });
                break;
            }
        })
        .detach();
    }

    fn run_self_update_terminal(&mut self, cx: &mut Context<Self>) {
        let cmd = "encore update; echo; read -n1 -r -p 'Press any key to close…'";
        let sh = format!(
            "if command -v omarchy-launch-floating-terminal-with-presentation >/dev/null; then \
             omarchy-launch-floating-terminal-with-presentation \"bash -lc '{cmd}'\"; \
             else xdg-terminal-exec bash -lc \"{cmd}\"; fi"
        );
        match std::process::Command::new("sh")
            .args(["-c", &sh])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(_) => self.set_status("opened updater terminal for `encore update`", true),
            Err(e) => self.set_status(format!("could not open updater terminal: {e}"), false),
        }
        cx.notify();
    }

    fn clear_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(Editing::Command { layout, index }) = self.editing.clone() {
            if let Some(d) = self.drafts.get_mut(&layout) {
                d.set_command(index, "");
            }
        }
        self.close_editor(window, cx);
    }

    fn start_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = self.selected_name() else {
            return;
        };
        if self.dirty(&name) {
            self.set_status(
                format!("`{name}` has unsaved edits; save or discard them before renaming"),
                false,
            );
            cx.notify();
            return;
        }
        self.open_editor(
            Editing::Rename {
                layout: name.clone(),
            },
            name,
            "new name: letters, digits, - and _",
            window,
            cx,
        );
    }

    fn rename(&mut self, from: &str, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.dirty(from) {
            self.set_status(format!("`{from}` has unsaved edits"), false);
            cx.notify();
            return;
        }
        let result =
            edit::rename_target(from, text).and_then(|to| store::rename(from, &to).map(|_| to));
        match result {
            Ok(to) => {
                self.drafts.remove(from);
                self.close_editor(window, cx);
                self.load_layouts();
                self.select_name(&to);
                self.set_status(format!("renamed `{from}` to `{to}`"), true);
            }
            Err(e) => self.set_status(format!("rename failed: {e:#}"), false),
        }
        cx.notify();
    }

    fn ask_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_editor(window, cx);
        self.confirm_delete = self.selected_name();
        cx.notify();
    }

    fn delete_confirmed(&mut self, cx: &mut Context<Self>) {
        let Some(name) = self.confirm_delete.take() else {
            return;
        };
        match store::delete(&name) {
            Ok(()) => {
                self.drafts.remove(&name);
                self.load_layouts();
                self.refresh_live_state();
                let mut text = format!("deleted `{name}`");
                if name == store::AUTO {
                    text.push_str("; `encore watch` writes a new one within a minute");
                }
                self.set_status(text, true);
            }
            Err(e) => self.set_status(format!("delete failed: {e:#}"), false),
        }
        cx.notify();
    }

    fn select_name(&mut self, name: &str) {
        if let Some(i) = self.layouts.iter().position(|l| l.name == name) {
            self.selected = i;
        }
    }

    fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.editing, Some(Editing::Filter)) {
            self.filter_query.clear();
            self.sync_selection_to_filter();
        }
        self.close_editor(window, cx);
    }

    fn close_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing.take().is_some() {
            window.focus(&self.focus);
        }
        cx.notify();
    }

    fn save_edits(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_editor(window, cx);
        let Some(name) = self.selected_name() else {
            return;
        };
        let Some(d) = self.drafts.get(&name) else {
            return;
        };
        match edit::save_draft(&store::layouts_dir(), d) {
            Ok(_) => {
                let n = d.changed_windows();
                self.drafts.remove(&name);
                self.load_layouts();
                self.set_status(format!("saved edits to {n} window(s) of `{name}`"), true);
            }
            Err(e) => self.set_status(format!("{e:#}"), false),
        }
        cx.notify();
    }

    fn discard_edits(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_editor(window, cx);
        if let Some(name) = self.selected_name() {
            if self.drafts.remove(&name).is_some() {
                self.set_status(format!("discarded edits to `{name}`"), true);
            }
        }
        cx.notify();
    }

    fn keep_copy(&mut self, cx: &mut Context<Self>) {
        let Some(l) = self.visible_selected().and_then(|i| self.layouts.get(i)) else {
            return;
        };
        let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
        let mut copy = l.clone();
        copy.name = edit::copy_name(&l.name, &stamp);
        let name = copy.name.clone();
        let exists = store::path_for(&name).map(|p| p.exists()).unwrap_or(false);
        let result = if exists {
            Err(anyhow::anyhow!("`{name}` already exists"))
        } else {
            store::save(&copy)
        };
        match result {
            Ok(_) => {
                self.load_layouts();
                self.select_name(&name);
                self.set_status(format!("kept a copy as `{name}`; it can be edited"), true);
            }
            Err(e) => self.set_status(format!("could not keep a copy: {e:#}"), false),
        }
        cx.notify();
    }

    fn may_close(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.any_dirty() || self.close_warned {
            return true;
        }
        self.close_warned = true;
        let mut parts: Vec<String> = self
            .drafts
            .iter()
            .filter(|(_, d)| d.is_dirty())
            .map(|(n, _)| n.clone())
            .collect();
        if self.config_dirty {
            parts.push("settings".into());
        }
        self.set_status(
            format!(
                "unsaved edits to {}; close again to discard them",
                parts.join(", ")
            ),
            false,
        );
        cx.notify();
        false
    }

    fn restore_selected(&mut self, cx: &mut Context<Self>) {
        self.confirm_switch = None;
        self.confirm_switch_busy.clear();
        self.run_layout_op(LayoutOp::Restore, cx);
    }

    fn open_selected_on_empty_ws(&mut self, cx: &mut Context<Self>) {
        self.confirm_switch = None;
        self.confirm_switch_busy.clear();
        self.run_layout_op(LayoutOp::OpenEmptyWs, cx);
    }

    fn request_switch_preview(&mut self, cx: &mut Context<Self>) {
        let Some(name) = self.selected_name() else {
            return;
        };
        if self.confirm_switch.as_deref() == Some(name.as_str()) {
            self.confirm_switch = None;
            self.confirm_switch_busy.clear();
        } else {
            self.refresh_live_state();
            let busy_items = self
                .current()
                .filter(|_| self.config.warn_before_exit)
                .map(|layout| {
                    let (to_close, _) = restore::plan_switch_actions(
                        layout,
                        &self.live_clients,
                        &self.config,
                    );
                    let closing: Vec<hypr::Client> = to_close
                        .iter()
                        .filter_map(|&i| self.live_clients.get(i).cloned())
                        .collect();
                    if closing.is_empty() {
                        Vec::new()
                    } else {
                        encore::busy::detect_for_clients(&self.config, &closing).items
                    }
                })
                .unwrap_or_default();
            self.confirm_switch_busy = busy_items;
            self.confirm_switch = Some(name);
        }
        cx.notify();
    }

    fn confirm_switch_now(&mut self, cx: &mut Context<Self>) {
        self.confirm_switch = None;
        self.confirm_switch_busy.clear();
        self.run_layout_op(LayoutOp::Switch, cx);
    }

    fn start_hook_edit(&mut self, is_enter: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(name) = self.selected_name() else {
            return;
        };
        if edit::auto_layout(&name).is_some() {
            return;
        }
        let initial = self
            .current()
            .and_then(|l| {
                if is_enter {
                    l.on_enter.clone()
                } else {
                    l.on_leave.clone()
                }
            })
            .unwrap_or_default();
        let _ = self.draft_mut();
        let placeholder = if is_enter {
            "shell command run after entering this layout (empty clears)"
        } else {
            "shell command run before leaving this layout (empty clears)"
        };
        let mode = if is_enter {
            Editing::HookEnter { layout: name }
        } else {
            Editing::HookLeave { layout: name }
        };
        self.open_editor(mode, initial, placeholder, window, cx);
    }

    fn clear_hook(&mut self, is_enter: bool, cx: &mut Context<Self>) {
        let Some(name) = self.selected_name() else {
            return;
        };
        if edit::auto_layout(&name).is_some() {
            return;
        }
        if let Some(d) = self.draft_mut() {
            if is_enter {
                d.set_on_enter("");
            } else {
                d.set_on_leave("");
            }
            self.close_warned = false;
        }
        cx.notify();
    }

    fn move_tile_to_workspace(
        &mut self,
        drag: &DraggedTile,
        ws_id: i32,
        ws_name: &str,
        monitor: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        if edit::auto_layout(&drag.layout).is_some() {
            return;
        }
        if self.selected_name().as_deref() != Some(drag.layout.as_str()) {
            return;
        }
        if let Some(d) = self.draft_mut() {
            if d.move_to_workspace(drag.window_idx, ws_id, ws_name, monitor) {
                self.close_warned = false;
                self.set_status(
                    format!("moved `{}` to workspace {ws_name} (save edits to keep)", drag.label),
                    true,
                );
            }
        }
        cx.notify();
    }

    fn prunable_backup_names(&self) -> Vec<String> {
        self.layouts
            .iter()
            .filter(|l| {
                l.name == "last-skipped"
                    || (1..=store::BACKUPS).any(|n| l.name == store::backup_name(n))
            })
            .map(|l| l.name.clone())
            .collect()
    }

    fn request_prune_backups(&mut self, cx: &mut Context<Self>) {
        if self.prunable_backup_names().is_empty() {
            self.confirm_prune = false;
            self.set_status("no backup generations to clear", true);
        } else {
            self.confirm_delete = None;
            self.confirm_save_overwrite = None;
            self.confirm_prune = !self.confirm_prune;
        }
        cx.notify();
    }

    fn prune_stale_backups(&mut self, cx: &mut Context<Self>) {
        self.confirm_prune = false;
        let to_prune = self.prunable_backup_names();
        if to_prune.is_empty() {
            self.set_status("no backup generations to clear", true);
            cx.notify();
            return;
        }
        let mut removed = 0usize;
        for name in &to_prune {
            if store::delete(name).is_ok() {
                self.drafts.remove(name);
                removed += 1;
            }
        }
        self.load_layouts();
        self.refresh_live_state();
        self.set_status(format!("deleted {removed} backup layout(s)"), true);
        cx.notify();
    }

    fn run_layout_op(&mut self, op: LayoutOp, cx: &mut Context<Self>) {
        if self.restoring {
            return;
        }
        let Some(mut layout) = self
            .visible_selected()
            .and_then(|i| self.layouts.get(i))
            .cloned()
        else {
            return;
        };
        if self.dirty(&layout.name) {
            self.set_status(
                format!(
                    "`{}` has unsaved edits; save or discard them before {}",
                    layout.name,
                    match op {
                        LayoutOp::Switch => "switching",
                        LayoutOp::OpenEmptyWs => "opening on an empty workspace",
                        LayoutOp::Restore => "restoring",
                    }
                ),
                false,
            );
            cx.notify();
            return;
        }
        // When opening on an empty workspace with a single workspace filter active,
        // slice the layout down to just that workspace so users can stamp any
        // individual workspace card onto a fresh workspace.
        let mut target_empty_ws: Option<i32> = None;
        if op == LayoutOp::OpenEmptyWs {
            if let Some(ws_filter) = self.selected_workspace.as_ref() {
                layout
                    .windows
                    .retain(|w| &WsKey::from_window(w) == ws_filter);
            }
            match restore::remap_to_empty_workspace(&layout) {
                Ok((remapped, empty_id)) => {
                    layout = remapped;
                    target_empty_ws = Some(empty_id);
                }
                Err(e) => {
                    self.set_status(format!("could not find an empty workspace: {e:#}"), false);
                    cx.notify();
                    return;
                }
            }
        }
        let opts = restore::Options {
            stagger: Duration::from_millis(self.config.restore_stagger_ms),
            missing_only: match op {
                LayoutOp::Switch => true,
                LayoutOp::OpenEmptyWs => false,
                LayoutOp::Restore => !self.restore_all,
            },
            arrange: self.restore_arrange,
            force: op == LayoutOp::Switch,
            focus_workspaces: op == LayoutOp::OpenEmptyWs,
            ..Default::default()
        };
        self.restoring = true;
        let start_msg = match op {
            LayoutOp::Switch => format!("Switching to `{}`…", layout.name),
            LayoutOp::OpenEmptyWs => format!(
                "Opening `{}` on empty WS {}…",
                layout.name,
                target_empty_ws.unwrap_or(1)
            ),
            LayoutOp::Restore => format!("Starting restore of `{}`…", layout.name),
        };
        self.restore_progress = Some(start_msg.clone());
        self.set_status(start_msg, true);
        cx.notify();

        let (tx, rx) = mpsc::channel::<RestoreEvent>();
        let (done_tx, done_rx) = mpsc::channel::<anyhow::Result<restore::Report>>();
        let name = layout.name.clone();
        std::thread::spawn(move || {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match op {
                LayoutOp::Switch => restore::switch_with_progress(&layout, &opts, true, |ev| {
                    let _ = tx.send(ev);
                }),
                LayoutOp::Restore | LayoutOp::OpenEmptyWs => {
                    restore::restore_with_progress(&layout, &opts, |ev| {
                        let _ = tx.send(ev);
                    })
                }
            }))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("operation panicked")));
            let _ = done_tx.send(res);
        });

        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
            let mut latest: Option<String> = None;
            while let Ok(ev) = rx.try_recv() {
                latest = Some(match ev {
                    RestoreEvent::Closing { count } => {
                        format!("Closing {count} unrelated window(s)…")
                    }
                    RestoreEvent::Launching {
                        index,
                        total,
                        label,
                    } => format!("Launching {index}/{total}: {label}…"),
                    RestoreEvent::WaitingHandoff { label } => {
                        format!("Waiting for {label} before hand-off…")
                    }
                    RestoreEvent::Fixup { pending } => {
                        format!("Checking placement of {pending} window(s)…")
                    }
                    RestoreEvent::Arranging { workspaces } => {
                        format!("Arranging {workspaces} workspace(s)…")
                    }
                    RestoreEvent::Grouping { groups } => {
                        format!("Restoring {groups} window group(s)…")
                    }
                });
            }
            if let Ok(result) = done_rx.try_recv() {
                let _ = this.update(cx, |this, cx| {
                    this.restoring = false;
                    this.restore_progress = None;
                    this.load_layouts();
                    this.select_name(&name);
                    this.refresh_live_state();
                    let at = chrono::Local::now().format("%H:%M").to_string();
                    match result {
                        Ok(r) => {
                            let status_line = if let Some(ws_id) = target_empty_ws {
                                format!("opened `{name}` on empty WS {ws_id} — {}", report::summary(&name, &r))
                            } else {
                                report::summary(&name, &r)
                            };
                            this.set_status(status_line, r.failed.is_empty());
                            let sections = report::sections(&r);
                            this.last_restore = Some(LastRestore {
                                layout: name,
                                at,
                                result: Ok(sections),
                                outcomes: r.outcomes,
                                pending_tx: r.pending_transaction,
                            });
                        }
                        Err(e) => {
                            let verb = match op {
                                LayoutOp::Switch => "switch",
                                LayoutOp::OpenEmptyWs => "open on empty workspace",
                                LayoutOp::Restore => "restore",
                            };
                            let text = format!("{verb} failed: {e:#}");
                            this.set_status(text.clone(), false);
                            this.last_restore = Some(LastRestore {
                                layout: name,
                                at,
                                result: Err(text),
                                outcomes: Vec::new(),
                                pending_tx: None,
                            });
                        }
                    }
                    cx.notify();
                });
                break;
            }
            if let Some(msg) = latest {
                if this
                    .update(cx, |this, cx| {
                        this.restore_progress = Some(msg.clone());
                        this.set_status(msg, true);
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    // ---- keyboard action handlers -------------------------------------------

    fn on_select_prev(&mut self, _: &SelectPrev, window: &mut Window, cx: &mut Context<Self>) {
        let visible = self.visible_layout_indices();
        if visible.is_empty() {
            return;
        }
        let next = match visible.iter().position(|&i| i == self.selected) {
            Some(pos) if pos > 0 => visible[pos - 1],
            Some(_) => return,
            None => visible[0],
        };
        self.select(next, window, cx);
    }

    fn on_select_next(&mut self, _: &SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        let visible = self.visible_layout_indices();
        if visible.is_empty() {
            return;
        }
        let next = match visible.iter().position(|&i| i == self.selected) {
            Some(pos) if pos + 1 < visible.len() => visible[pos + 1],
            Some(_) => return,
            None => visible[0],
        };
        self.select(next, window, cx);
    }

    fn on_refresh(&mut self, _: &Refresh, _: &mut Window, cx: &mut Context<Self>) {
        self.reload(cx);
    }

    fn on_save_action(&mut self, _: &SaveAction, window: &mut Window, cx: &mut Context<Self>) {
        if self.view == ViewMode::Settings {
            if self.config_dirty {
                self.save_config(cx);
            }
            return;
        }
        if self.selected_name().is_some_and(|n| self.dirty(&n)) {
            self.save_edits(window, cx);
        } else {
            self.start_save_snapshot(window, cx);
        }
    }

    fn on_rename_action(&mut self, _: &RenameAction, window: &mut Window, cx: &mut Context<Self>) {
        if self.view == ViewMode::Layouts {
            self.start_rename(window, cx);
        }
    }

    fn on_delete_action(&mut self, _: &DeleteAction, window: &mut Window, cx: &mut Context<Self>) {
        if self.view == ViewMode::Layouts {
            self.ask_delete(window, cx);
        }
    }

    fn on_toggle_settings(
        &mut self,
        _: &ToggleSettings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_editor(window, cx);
        self.view = if self.view == ViewMode::Settings {
            ViewMode::Layouts
        } else {
            if self.doctor_report.is_none() {
                self.refresh_diagnostics(cx);
            }
            self.check_updates_async(false, cx);
            ViewMode::Settings
        };
        cx.notify();
    }

    fn on_focus_filter(&mut self, _: &FocusFilter, window: &mut Window, cx: &mut Context<Self>) {
        self.start_filter(window, cx);
    }

    fn on_escape_action(&mut self, _: &EscapeAction, window: &mut Window, cx: &mut Context<Self>) {
        if self.editing.is_some() {
            self.close_editor(window, cx);
        } else if self.header_menu_open || self.restore_options_open {
            self.header_menu_open = false;
            self.restore_options_open = false;
            cx.notify();
        } else if self.confirm_delete.is_some()
            || self.confirm_save_overwrite.is_some()
            || self.confirm_prune
            || self.confirm_switch.is_some()
        {
            self.confirm_delete = None;
            self.confirm_save_overwrite = None;
            self.confirm_prune = false;
            self.confirm_switch = None;
            self.confirm_switch_busy.clear();
            cx.notify();
        } else if self.inspector_expanded {
            self.inspector_expanded = false;
            cx.notify();
        } else if self.highlighted.is_some() {
            self.highlighted = None;
            cx.notify();
        } else if !self.filter_query.is_empty() {
            self.filter_query.clear();
            cx.notify();
        } else if self.selected_workspace.is_some() {
            self.selected_workspace = None;
            cx.notify();
        } else if self.last_restore.is_some() {
            self.last_restore = None;
            cx.notify();
        } else if self.view == ViewMode::Settings {
            self.view = ViewMode::Layouts;
            cx.notify();
        }
    }

    fn on_restore_action(&mut self, _: &RestoreAction, _: &mut Window, cx: &mut Context<Self>) {
        if self.view == ViewMode::Layouts {
            self.restore_selected(cx);
        }
    }

    // ---- rendering ----------------------------------------------------------

    fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let query = self.filter_query.trim().to_ascii_lowercase();

        let matching: Vec<(usize, &Layout)> = self
            .layouts
            .iter()
            .enumerate()
            .filter(|(_, l)| Self::layout_matches_filter(l, &query))
            .collect();

        let mut session_primary: Vec<(usize, &Layout)> = Vec::new();
        for &(i, l) in &matching {
            if l.name == store::AUTO {
                session_primary.push((i, l));
            }
        }
        for &(i, l) in &matching {
            if l.name == store::PREVIOUS {
                session_primary.push((i, l));
            }
        }
        let backup_rows: Vec<(usize, &Layout)> = matching
            .iter()
            .copied()
            .filter(|(_, l)| metrics::is_backup_name(&l.name) || l.name == "last-skipped")
            .collect();
        let saved_rows: Vec<(usize, &Layout)> = matching
            .iter()
            .copied()
            .filter(|(_, l)| !is_auto_kind(&l.name) && !store::is_profile_layout(&l.name))
            .collect();
        let profile_rows: Vec<(usize, &Layout)> = matching
            .iter()
            .copied()
            .filter(|(_, l)| store::is_profile_layout(&l.name))
            .collect();

        let live_profile_key = encore::model::monitor_profile_key_from_names(
            self.live_monitors.iter().map(String::as_str),
        );
        let show_backups = self.backups_expanded || !query.is_empty();

        let render_row = |(i, l): (usize, &Layout), indent: bool, cx: &mut Context<Self>| {
            let selected = self.view == ViewMode::Layouts && i == self.selected;
            let dirty = self.dirty(&l.name);
            let skipped = l.name == "last-skipped";
            let is_previous = l.name == store::PREVIOUS;
            let is_latest = l.name == store::AUTO;
            let profile_key = l.name.strip_prefix(store::PROFILE_PREFIX);
            let is_template =
                !is_auto_kind(&l.name) && profile_key.is_none() && l.is_workspace_template();
            let is_live_profile =
                profile_key.is_some() && profile_key == live_profile_key.as_deref();
            let row_icon: &'static str = if is_latest {
                "󰁯"
            } else if is_previous {
                "󰕌"
            } else if profile_key.is_some() {
                "󰍹"
            } else if skipped {
                "!"
            } else if metrics::is_backup_name(&l.name) {
                "󰋚"
            } else {
                "󰕮"
            };
            let display_name = metrics::friendly_layout_name(&l.name, l.saved_at);

            div()
                .id(ElementId::NamedInteger("layout".into(), i as u64))
                .relative()
                .mx_2()
                .my(px(1.))
                .pl(if indent { px(24.) } else { px(10.) })
                .pr(px(10.))
                .py(px(7.))
                .rounded(px(6.))
                .cursor_pointer()
                .overflow_hidden()
                .when(selected, |d| d.bg(t.tint(t.accent, 0.16)))
                .when(!selected, |d| {
                    d.hover(move |s| s.bg(t.tint(t.fg, 0.06)))
                })
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.header_menu_open = false;
                    this.restore_options_open = false;
                    this.inspector_expanded = false;
                    this.select(i, window, cx);
                }))
                // Narrow 3px leading accent indicator on selected row (matching reference)
                .when(selected, |d| {
                    d.child(
                        div()
                            .absolute()
                            .left_0()
                            .top(px(4.))
                            .bottom(px(4.))
                            .w(px(3.))
                            .rounded_r(px(2.))
                            .bg(t.accent),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .text_color(if skipped {
                                    t.red
                                } else if selected {
                                    t.accent
                                } else {
                                    t.fg_dim
                                })
                                .child(row_icon),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_ellipsis()
                                .text_sm()
                                .font_weight(if selected {
                                    FontWeight::MEDIUM
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(if selected { t.fg_bright } else { t.fg })
                                .child(display_name),
                        )
                        .when(is_template, |d| {
                            d.child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(10.))
                                    .px(px(5.))
                                    .rounded(px(4.))
                                    .bg(t.tint(t.cyan, 0.16))
                                    .text_color(t.cyan)
                                    .child("ws"),
                            )
                        })
                        .when(is_live_profile, |d| {
                            d.child(
                                div()
                                    .w(px(7.))
                                    .h(px(7.))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(t.green),
                            )
                        })
                        .when(skipped, |d| {
                            d.child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(10.))
                                    .text_color(t.red)
                                    .child("skipped"),
                            )
                        })
                        .when(dirty, |d| {
                            d.child(
                                div()
                                    .w(px(6.))
                                    .h(px(6.))
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .bg(t.yellow),
                            )
                        }),
                )
        };

        let is_filtering = matches!(self.editing, Some(Editing::Filter));
        let settings_active = self.view == ViewMode::Settings;
        let has_prunable = backup_rows.iter().any(|(_, l)| {
            l.name == "last-skipped" || metrics::is_backup_name(&l.name)
        });

        div()
            .w(px(metrics::SIDEBAR_WIDTH))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .bg(t.bg_dark)
            .border_r_1()
            .border_color(t.hairline())
            // Brand header
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px_4()
                    .pt_4()
                    .pb_3()
                    .child(encore_logo(20.0, t))
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::BOLD)
                            .text_color(t.fg_bright)
                            .child("Encore"),
                    ),
            )
            // Persistent Filter layouts field (matching reference)
            .child(
                div()
                    .px_3()
                    .pb_3()
                    .child(if is_filtering {
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(input_box(t, self.input.clone()))
                            .child(small_button(
                                "clear-filter",
                                "×",
                                t,
                                cx.listener(|this, _, window, cx| {
                                    this.filter_query.clear();
                                    this.sync_selection_to_filter();
                                    this.close_editor(window, cx);
                                }),
                            ))
                            .into_any_element()
                    } else {
                        div()
                            .id("filter-btn")
                            .w_full()
                            .px(px(10.))
                            .py(px(6.))
                            .rounded(px(6.))
                            .bg(t.tint(t.fg, 0.05))
                            .border_1()
                            .border_color(if !self.filter_query.is_empty() {
                                t.tint(t.accent, 0.55)
                            } else {
                                t.hairline()
                            })
                            .cursor_pointer()
                            .hover(move |s| s.border_color(t.tint(t.fg, 0.35)))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.start_filter(window, cx)
                            }))
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(div().text_xs().text_color(t.fg_dim).child("󰍉"))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_ellipsis()
                                    .text_xs()
                                    .text_color(if self.filter_query.is_empty() {
                                        t.fg_dim
                                    } else {
                                        t.fg_bright
                                    })
                                    .child(if self.filter_query.is_empty() {
                                        "Filter layouts".to_string()
                                    } else {
                                        self.filter_query.clone()
                                    }),
                            )
                            .child(if self.filter_query.is_empty() {
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(10.5))
                                    .text_color(t.fg_dim)
                                    .child("Ctrl F")
                                    .into_any_element()
                            } else {
                                div()
                                    .id("clear-filter-inline")
                                    .flex_shrink_0()
                                    .px_1()
                                    .text_xs()
                                    .text_color(t.fg_dim)
                                    .hover(move |s| s.text_color(t.fg_bright))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.filter_query.clear();
                                        this.sync_selection_to_filter();
                                        this.close_editor(window, cx);
                                    }))
                                    .child("×")
                                    .into_any_element()
                            })
                            .into_any_element()
                    }),
            )
            // Scrollable navigation groups: SESSION -> SAVED LAYOUTS -> MONITOR PROFILES
            .child(
                div()
                    .id("layout-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.sidebar_scroll)
                    .w_full()
                    .pb_2()
                    .flex()
                    .flex_col()
                    .when(matching.is_empty() && !query.is_empty(), |d| {
                        d.child(
                            div()
                                .px_4()
                                .py_4()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(t.fg_dim)
                                        .child(format!(
                                            "No layouts match \"{}\".",
                                            self.filter_query
                                        )),
                                )
                                .child(small_button(
                                    "sidebar-clear-filter",
                                    "Clear filter",
                                    t,
                                    cx.listener(|this, _, window, cx| {
                                        this.filter_query.clear();
                                        this.sync_selection_to_filter();
                                        this.close_editor(window, cx);
                                    }),
                                )),
                        )
                    })
                    // 1. SESSION
                    .when(!session_primary.is_empty() || !backup_rows.is_empty(), |d| {
                        d.child(
                            div()
                                .px_4()
                                .pt_1()
                                .pb_1()
                                .text_size(px(10.5))
                                .text_color(t.fg_dim)
                                .font_weight(FontWeight::SEMIBOLD)
                                .child("SESSION"),
                        )
                        .children(
                            session_primary
                                .into_iter()
                                .map(|r| render_row(r, false, cx)),
                        )
                        .when(!backup_rows.is_empty(), |d| {
                            let bcount = backup_rows.len();
                            d.child(
                                div()
                                    .id("toggle-backups")
                                    .mx_2()
                                    .my(px(1.))
                                    .px(px(10.))
                                    .py(px(7.))
                                    .rounded(px(6.))
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(t.tint(t.fg, 0.06)))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.backups_expanded = !this.backups_expanded;
                                        cx.notify();
                                    }))
                                    .flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(div().text_xs().text_color(t.fg_dim).child("󰆏"))
                                    .child(
                                        div()
                                            .flex_1()
                                            .text_sm()
                                            .text_color(t.fg)
                                            .child("Backups"),
                                    )
                                    .when(show_backups && has_prunable, |row| {
                                        row.child(
                                            div()
                                                .id("prune-backups")
                                                .text_size(px(10.5))
                                                .px(px(5.))
                                                .rounded(px(4.))
                                                .text_color(t.fg_dim)
                                                .hover(move |s| {
                                                    s.bg(t.tint(t.red, 0.16)).text_color(t.red)
                                                })
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.request_prune_backups(cx)
                                                }))
                                                .child("Clear"),
                                        )
                                    })
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(t.fg_dim)
                                            .child(if show_backups {
                                                "▾".to_string()
                                            } else if bcount > 0 {
                                                "›".to_string()
                                            } else {
                                                String::new()
                                            }),
                                    ),
                            )
                            .when(show_backups, |d| {
                                d.children(
                                    backup_rows
                                        .into_iter()
                                        .map(|r| render_row(r, true, cx)),
                                )
                            })
                        })
                    })
                    // 2. SAVED LAYOUTS (always shown with `+` save current session action)
                    .child(
                        div()
                            .px_4()
                            .pt_4()
                            .pb_1()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(10.5))
                                    .text_color(t.fg_dim)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("SAVED LAYOUTS"),
                            )
                            .child(
                                div()
                                    .id("sidebar-save-new")
                                    .px(px(7.))
                                    .py(px(2.))
                                    .rounded(px(5.))
                                    .border_1()
                                    .border_color(t.hairline())
                                    .cursor_pointer()
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(t.fg)
                                    .hover(move |s| {
                                        s.bg(t.tint(t.fg, 0.08))
                                            .border_color(t.accent)
                                            .text_color(t.fg_bright)
                                    })
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.start_save_snapshot(window, cx)
                                    }))
                                    .child("+ New"),
                            ),
                    )
                    .when(saved_rows.is_empty() && query.is_empty(), |d| {
                        d.child(
                            div()
                                .px_4()
                                .py_1()
                                .text_xs()
                                .text_color(t.fg_dim)
                                .child("Click + New to save a workspace or session"),
                        )
                    })
                    .children(saved_rows.into_iter().map(|r| render_row(r, false, cx)))
                    // 3. MONITOR PROFILES
                    .when(!profile_rows.is_empty(), |d| {
                        d.child(
                            div()
                                .px_4()
                                .pt_4()
                                .pb_1()
                                .text_size(px(10.5))
                                .text_color(t.fg_dim)
                                .font_weight(FontWeight::SEMIBOLD)
                                .child("MONITOR PROFILES"),
                        )
                        .children(
                            profile_rows
                                .into_iter()
                                .map(|r| render_row(r, false, cx)),
                        )
                    }),
            )
            // Inline editor / confirmation popover (only rendered when active)
            .child(self.sidebar_actions(cx))
            // Anchored bottom navigation: Ask Agent + Settings (matching reference)
            .child(
                div()
                    .px_2()
                    .py_2()
                    .border_t_1()
                    .border_color(t.hairline())
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .id("open-agent")
                            .w_full()
                            .px(px(10.))
                            .py(px(7.))
                            .rounded(px(6.))
                            .cursor_pointer()
                            .hover(move |s| s.bg(t.tint(t.accent, 0.14)))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.launch_agent_helper(None, cx)
                            }))
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .child(div().text_sm().text_color(t.accent).child("✦"))
                            .child(
                                div()
                                    .flex_1()
                                    .text_sm()
                                    .text_color(t.fg)
                                    .child("Ask Agent"),
                            ),
                    )
                    .child(
                        div()
                            .id("open-settings")
                            .w_full()
                            .px(px(10.))
                            .py(px(7.))
                            .rounded(px(6.))
                            .cursor_pointer()
                            .when(settings_active, |d| d.bg(t.tint(t.accent, 0.16)))
                            .when(!settings_active, |d| {
                                d.hover(move |s| s.bg(t.tint(t.fg, 0.06)))
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.on_toggle_settings(&ToggleSettings, window, cx)
                            }))
                            .flex()
                            .items_center()
                            .gap(px(10.))
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(if settings_active {
                                        t.accent
                                    } else {
                                        t.fg_dim
                                    })
                                    .child("⚙"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .text_sm()
                                    .text_color(if settings_active {
                                        t.fg_bright
                                    } else {
                                        t.fg
                                    })
                                    .child("Settings"),
                            )
                            .when(self.config_dirty, |d| {
                                d.child(
                                    div()
                                        .w(px(6.))
                                        .h(px(6.))
                                        .rounded_full()
                                        .bg(t.yellow),
                                )
                            }),
                    ),
            )
    }

    fn sidebar_actions(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme;
        let bar = div()
            .flex()
            .flex_col()
            .gap_2()
            .px_3()
            .py_3()
            .border_t_1()
            .border_color(t.hairline());

        if matches!(self.editing, Some(Editing::SaveAs)) {
            let ws_only = self.save_current_ws_only;
            return bar
                .child(
                    div()
                        .text_xs()
                        .text_color(t.fg_dim)
                        .child(if ws_only {
                            "Save active workspace as template"
                        } else {
                            "Save full session as"
                        }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(pill_toggle(
                            "save-mode-full",
                            "Full session",
                            !ws_only,
                            t,
                            cx.listener(|this, _, _, cx| {
                                this.save_current_ws_only = false;
                                cx.notify();
                            }),
                        ))
                        .child(pill_toggle(
                            "save-mode-ws",
                            "Current WS",
                            ws_only,
                            t,
                            cx.listener(|this, _, _, cx| {
                                this.save_current_ws_only = true;
                                cx.notify();
                            }),
                        )),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(t.fg_dim)
                        .child(if ws_only {
                            "Reusable template (e.g. coding, trading) — open anytime on an empty workspace."
                        } else {
                            "Snapshots all open workspaces — ideal for context switching or login restore."
                        }),
                )
                .child(input_box(t, self.input.clone()))
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(small_button(
                            "saveas-apply",
                            "Save",
                            t,
                            cx.listener(|this, _, window, cx| this.submit_input(window, cx)),
                        ))
                        .child(small_button(
                            "saveas-cancel",
                            "Cancel",
                            t,
                            cx.listener(|this, _, window, cx| this.cancel_edit(window, cx)),
                        )),
                )
                .into_any_element();
        }

        if let Some(target_name) = self.confirm_save_overwrite.clone() {
            return bar
                .child(div().text_xs().text_color(t.yellow).child(format!(
                    "Overwrite existing layout `{target_name}`? Hooks, command overrides, and disabled flags on matching windows will be preserved."
                )))
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            div()
                                .id("saveas-overwrite-confirm")
                                .flex_shrink_0()
                                .text_xs()
                                .px_2()
                                .py(px(2.))
                                .rounded_sm()
                                .bg(t.accent)
                                .text_color(t.bg)
                                .cursor_pointer()
                                .hover(|s| s.opacity(0.85))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.confirm_save_overwrite_now(cx)
                                }))
                                .child("Overwrite"),
                        )
                        .child(small_button(
                            "saveas-overwrite-cancel",
                            "Cancel",
                            t,
                            cx.listener(|this, _, _, cx| {
                                this.confirm_save_overwrite = None;
                                cx.notify();
                            }),
                        )),
                )
                .into_any_element();
        }

        if self.confirm_prune {
            let names = self.prunable_backup_names();
            return bar
                .child(div().text_xs().text_color(t.red).child(format!(
                    "Delete all {} backup layout(s) ({})? Current `last` is kept; this cannot be undone.",
                    names.len(),
                    names.join(", ")
                )))
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            div()
                                .id("prune-confirm")
                                .flex_shrink_0()
                                .text_xs()
                                .px_2()
                                .py(px(2.))
                                .rounded_sm()
                                .bg(t.red)
                                .text_color(t.bg)
                                .cursor_pointer()
                                .hover(|s| s.opacity(0.85))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.prune_stale_backups(cx)
                                }))
                                .child("Delete backups"),
                        )
                        .child(small_button(
                            "prune-cancel",
                            "Cancel",
                            t,
                            cx.listener(|this, _, _, cx| {
                                this.confirm_prune = false;
                                cx.notify();
                            }),
                        )),
                )
                .into_any_element();
        }

        let Some(name) = self.selected_name() else {
            return div().into_any_element();
        };
        if matches!(&self.editing, Some(Editing::Rename { layout }) if *layout == name) {
            return bar
                .child(div().text_xs().text_color(t.fg_dim).child("New name"))
                .child(input_box(t, self.input.clone()))
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(small_button(
                            "rename-apply",
                            "Rename",
                            t,
                            cx.listener(|this, _, window, cx| this.submit_input(window, cx)),
                        ))
                        .child(small_button(
                            "rename-cancel",
                            "Cancel",
                            t,
                            cx.listener(|this, _, window, cx| this.cancel_edit(window, cx)),
                        )),
                )
                .into_any_element();
        }
        if self.confirm_delete.as_deref() == Some(name.as_str()) {
            let mut warning =
                format!("Delete `{name}`? The file is removed; this cannot be undone.");
            if name == store::AUTO {
                warning.push_str(
                    " Login restore uses `last`; there is none until the watcher writes a new one.",
                );
            }
            return bar
                .child(div().text_xs().text_color(t.red).child(warning))
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            div()
                                .id("delete-confirm")
                                .flex_shrink_0()
                                .text_xs()
                                .px_2()
                                .py(px(2.))
                                .rounded_sm()
                                .bg(t.red)
                                .text_color(t.bg)
                                .cursor_pointer()
                                .hover(|s| s.opacity(0.85))
                                .on_click(cx.listener(|this, _, _, cx| this.delete_confirmed(cx)))
                                .child("Delete"),
                        )
                        .child(small_button(
                            "delete-cancel",
                            "Cancel",
                            t,
                            cx.listener(|this, _, _, cx| {
                                this.confirm_delete = None;
                                cx.notify();
                            }),
                        )),
                )
                .into_any_element();
        }
        // No active editor or confirmation: keep sidebar clean (Rename / Update / Delete live in the header `⋯` menu + F2/Delete shortcuts).
        div().into_any_element()
    }

    /// Mission-Control-style proportional workspace preview card with
    /// category-tinted tiles and centered app icons.
    /// Calm, borderless Mission-Control-style workspace preview matching the
    /// reference layout: workspace label sits above a proportional preview
    /// canvas; borders appear only for selection, floating windows, missing
    /// exceptions, and drag targets.
    fn hero_workspace_card(
        &self,
        ws: &WsKey,
        monitor: Option<&MonitorInfo>,
        windows: &[(usize, &WindowEntry)],
        live_match: &[Option<usize>],
        card_w: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme;
        let layout_name = self.selected_name().unwrap_or_default();
        let editable = !layout_name.is_empty() && edit::auto_layout(&layout_name).is_none();
        let is_filtered = self.selected_workspace.as_ref() == Some(ws);
        let first = windows[0].1;
        let ws_target_name = if first.workspace_name.is_empty() {
            ws.id.to_string()
        } else {
            first.workspace_name.clone()
        };
        let mon_target_name = monitor
            .map(|m| m.name.clone())
            .filter(|m| !m.is_empty())
            .or_else(|| (!first.monitor.is_empty()).then(|| first.monitor.clone()));
        let heading = metrics::workspace_heading(ws.id, &first.workspace_name);
        let layout_mode = windows
            .iter()
            .find_map(|(_, w)| w.tiled_layout.as_deref())
            .unwrap_or("");

        let (mx, my, mw, mh) = match monitor {
            Some(m) if m.width > 0 && m.height > 0 => {
                let scale = if m.scale > 0.0 { m.scale } else { 1.0 };
                let (rw, rh) = if m.transform % 2 == 1 {
                    (m.height as f32 / scale, m.width as f32 / scale)
                } else {
                    (m.width as f32 / scale, m.height as f32 / scale)
                };
                (m.x as f32, m.y as f32, rw.max(1.0), rh.max(1.0))
            }
            _ => {
                let max_x = windows
                    .iter()
                    .map(|(_, w)| (w.at[0] + w.size[0]).max(1))
                    .max()
                    .unwrap_or(1920) as f32;
                let max_y = windows
                    .iter()
                    .map(|(_, w)| (w.at[1] + w.size[1]).max(1))
                    .max()
                    .unwrap_or(1080) as f32;
                (0.0, 0.0, max_x, max_y)
            }
        };

        let box_w: f32 = card_w.max(140.0);
        let box_h: f32 = (box_w * (mh / mw)).clamp(112.0, 178.0);
        let pad: f32 = if windows.len() == 1 && !windows[0].1.floating {
            0.0
        } else {
            4.0
        };
        let sx = (box_w - 2.0 * pad) / mw;
        let sy = (box_h - 2.0 * pad) / mh;

        // Horizontal column layout for Hyprland `scrolling` workspaces.
        let is_scrolling = layout_mode == "scrolling";
        let mut scroll_rects: HashMap<usize, (f32, f32, f32, f32)> = HashMap::new();
        if is_scrolling {
            let mut cols: Vec<(usize, &WindowEntry)> = windows
                .iter()
                .copied()
                .filter(|(_, w)| !w.floating)
                .collect();
            cols.sort_by_key(|(i, w)| (w.at[0], *i));
            if !cols.is_empty() {
                let col_gap: f32 = 4.0;
                let avail_w =
                    (box_w - 2.0 * pad - col_gap * (cols.len() as f32 - 1.0)).max(16.0);
                let total_weight: f32 = cols
                    .iter()
                    .map(|(_, w)| (w.size[0].max(100)) as f32)
                    .sum();
                let mut cur_x = pad;
                let col_h = (box_h - 2.0 * pad).max(16.0);
                for (k, (idx, w)) in cols.iter().enumerate() {
                    let share = (w.size[0].max(100) as f32) / total_weight.max(1.0);
                    let cw = if k + 1 == cols.len() {
                        (box_w - pad - cur_x).max(12.0)
                    } else {
                        (avail_w * share).max(12.0)
                    };
                    scroll_rects.insert(*idx, (cur_x, pad, cw, col_h));
                    cur_x += cw + col_gap;
                }
            }
        }

        let single_tiled = windows.len() == 1 && !windows[0].1.floating;
        let has_only_floating = windows.iter().all(|(_, w)| w.floating);
        let backdrop_bg = if single_tiled {
            t.bg_light
        } else if has_only_floating {
            t.tint(t.bg_light, 0.52)
        } else {
            t.bg_dark
        };

        let drop_ws_id = ws.id;
        let drop_ws_name = ws_target_name.clone();
        let drop_mon_name = mon_target_name.clone();
        let card_id = SharedString::from(format!("hero-ws-card:{}:{}", ws.id, ws.name));
        let cap_id = SharedString::from(format!("hero-ws:{}:{}", ws.id, ws.name));
        let ws_for_tiles = ws.clone();
        let ws_for_cap = ws.clone();

        div()
            .id(card_id)
            .flex_shrink_0()
            .w(px(box_w))
            .flex()
            .flex_col()
            .gap(px(8.))
            // Clean workspace label sitting ABOVE the preview (clickable to filter)
            .child(
                div()
                    .id(cap_id)
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_workspace_filter(ws_for_cap.clone(), cx)
                    }))
                    .child(
                        div()
                            .truncate()
                            .text_ellipsis()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if is_filtered { t.accent } else { t.fg_bright })
                            .child(heading),
                    )
                    .when(is_filtered, |d| {
                        d.child(
                            div()
                                .text_xs()
                                .text_color(t.accent)
                                .child("Filtered"),
                        )
                    }),
            )
            // Borderless proportional preview canvas
            .child(
                div()
                    .relative()
                    .w(px(box_w))
                    .h(px(box_h))
                    .rounded(px(metrics::RADIUS_MEDIUM))
                    .bg(backdrop_bg)
                    .when(is_filtered, |d| {
                        d.border_1().border_color(t.tint(t.accent, 0.65))
                    })
                    .when(editable, |d| {
                        let target_ws_name = drop_ws_name.clone();
                        let target_mon_name = drop_mon_name.clone();
                        d.drag_over::<DraggedTile>(move |style, _, _, _| {
                            style
                                .border_1()
                                .border_color(t.yellow)
                                .bg(t.tint(t.yellow, 0.14))
                        })
                        .on_drop::<DraggedTile>(cx.listener(move |this, drag, _, cx| {
                            this.move_tile_to_workspace(
                                drag,
                                drop_ws_id,
                                &target_ws_name,
                                target_mon_name.as_deref(),
                                cx,
                            );
                        }))
                    })
                    .overflow_hidden()
                    .children(windows.iter().map(|&(i, w)| {
                        let (rx, ry, rw, rh) = if single_tiled {
                            (0.0, 0.0, box_w, box_h)
                        } else if let Some(&rect) = scroll_rects.get(&i) {
                            rect
                        } else if w.floating {
                            let raw_x = (pad + (w.at[0] as f32 - mx) * sx)
                                .clamp(pad + 6.0, box_w - pad - 48.0);
                            let raw_y = (pad + (w.at[1] as f32 - my) * sy)
                                .clamp(pad + 6.0, box_h - pad - 40.0);
                            let raw_w = ((w.size[0] as f32) * sx)
                                .clamp(44.0, (box_w - 2.0 * pad - 12.0).max(44.0));
                            let raw_h = ((w.size[1] as f32) * sy)
                                .clamp(36.0, (box_h - 2.0 * pad - 12.0).max(36.0));
                            // Keep floating window inside canvas bounds.
                            let fx = raw_x.min((box_w - pad - 6.0 - raw_w).max(pad + 6.0));
                            let fy = raw_y.min((box_h - pad - 6.0 - raw_h).max(pad + 6.0));
                            (fx, fy, raw_w, raw_h)
                        } else {
                            let gutter: f32 = 2.0;
                            let rx = (pad + (w.at[0] as f32 - mx) * sx)
                                .clamp(pad, box_w - pad - 16.0);
                            let ry = (pad + (w.at[1] as f32 - my) * sy)
                                .clamp(pad, box_h - pad - 16.0);
                            let rw = ((w.size[0] as f32) * sx - gutter)
                                .clamp(16.0, box_w - pad - rx);
                            let rh = ((w.size[1] as f32) * sy - gutter)
                                .clamp(16.0, box_h - pad - ry);
                            (rx, ry, rw, rh)
                        };

                        let resolved = self.icon_catalog.resolve_window(w);
                        let is_open = live_match.get(i).copied().flatten().is_some();
                        let is_missing = !is_open && !w.disabled;
                        let is_selected =
                            self.highlighted.as_ref() == Some(&(layout_name.clone(), i));

                        let tile_bg = if is_selected {
                            t.tint(t.accent, 0.16)
                        } else if w.floating {
                            t.tint(t.fg, 0.08)
                        } else {
                            t.bg_light
                        };
                        let tile_radius = if single_tiled {
                            metrics::RADIUS_MEDIUM
                        } else {
                            6.0
                        };
                        let show_icon = rw >= 22.0 && rh >= 22.0;
                        let show_text = rw >= 58.0 && rh >= 50.0;
                        let (img_px, glyph_px) = if rw >= 150.0 && rh >= 100.0 {
                            (metrics::APP_ICON_LARGE, 32.0)
                        } else if rw >= 88.0 && rh >= 68.0 {
                            (metrics::APP_ICON_MEDIUM, 24.0)
                        } else if rw >= 36.0 && rh >= 32.0 {
                            (metrics::APP_ICON_SMALL, 16.0)
                        } else {
                            (13.0, 12.0)
                        };
                        let tile_label = resolved.short_label(w);
                        let drag_payload = DraggedTile {
                            layout: layout_name.clone(),
                            window_idx: i,
                            label: tile_label.clone(),
                            bg: t.bg_dark,
                            border: t.accent,
                            fg: t.fg_bright,
                        };

                        div()
                            .id(ElementId::NamedInteger("minimap-tile".into(), i as u64))
                            .absolute()
                            .left(px(rx))
                            .top(px(ry))
                            .w(px(rw))
                            .h(px(rh))
                            .px(px(6.))
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .gap(px(6.))
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .rounded(px(tile_radius))
                            .bg(tile_bg)
                            // Borders strictly for meaning: selection, floating geometry, or missing exception
                            .when(is_selected, |d| {
                                d.border_2().border_color(t.accent)
                            })
                            .when(!is_selected && w.floating, |d| {
                                d.border_1().border_color(t.tint(t.fg, 0.24))
                            })
                            .when(!is_selected && !w.floating && is_missing, |d| {
                                d.border_1().border_color(t.tint(t.yellow, 0.55))
                            })
                            .when(w.disabled, |d| d.opacity(0.35))
                            .when(!is_selected, |d| {
                                d.hover(move |s| s.bg(t.tint(t.fg, 0.08)))
                            })
                            .on_click({
                                let ws_tile = ws_for_tiles.clone();
                                cx.listener(move |this, _, _, cx| {
                                    this.select_minimap_window(ws_tile.clone(), i, cx)
                                })
                            })
                            .when(editable, |d| {
                                d.on_drag(drag_payload, |drag, _, _, cx| {
                                    cx.new(|_| DragGhost {
                                        label: drag.label.clone(),
                                        bg: drag.bg,
                                        border: drag.border,
                                        fg: drag.fg,
                                    })
                                })
                            })
                            .when(show_icon, |d| {
                                d.child(
                                    div()
                                        .when(is_missing, |i| i.opacity(0.45))
                                        .child(render_app_icon(&resolved, img_px, glyph_px, t)),
                                )
                            })
                            .when(show_text, |d| {
                                d.child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .truncate()
                                        .text_ellipsis()
                                        .text_center()
                                        .text_xs()
                                        .text_color(if is_selected {
                                            t.fg_bright
                                        } else if is_missing {
                                            t.fg_dim
                                        } else {
                                            t.fg
                                        })
                                        .child(tile_label),
                                )
                            })
                            .when(is_missing && rw >= 64.0 && rh >= 74.0, |d| {
                                d.child(
                                    div()
                                        .text_size(px(10.))
                                        .text_color(t.yellow)
                                        .child("Missing"),
                                )
                            })
                    })),
            )
            .into_any_element()
    }

    fn detail(&self, viewport_w: f32, cx: &mut Context<Self>) -> AnyElement {
        if self.view == ViewMode::Settings {
            return self.settings_view(cx);
        }
        let t = self.theme;
        let Some(layout) = self.current() else {
            if !self.layouts.is_empty() && !self.filter_query.trim().is_empty() {
                return div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .items_center()
                    .justify_center()
                    .text_color(t.fg_dim)
                    .child(
                        div()
                            .text_lg()
                            .text_color(t.fg_bright)
                            .child(format!("No layouts match \"{}\"", self.filter_query.trim())),
                    )
                    .child("Clear the filter to view or act on your saved layouts.")
                    .child(button(
                        "detail-clear-filter",
                        "Clear filter",
                        t,
                        true,
                        false,
                        cx.listener(|this, _, window, cx| {
                            this.filter_query.clear();
                            this.sync_selection_to_filter();
                            this.close_editor(window, cx);
                        }),
                    ))
                    .into_any_element();
            }
            return div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_3()
                .items_center()
                .justify_center()
                .text_color(t.fg_dim)
                .child(encore_logo(36.0, t))
                .child(
                    div()
                        .text_lg()
                        .font_weight(FontWeight::BOLD)
                        .text_color(t.fg_bright)
                        .child("No layouts saved yet"),
                )
                .child("Save your current Hyprland session to get started, or run `encore save` in a terminal.")
                .child(button(
                    "empty-save",
                    "Save current session",
                    t,
                    true,
                    false,
                    cx.listener(|this, _, window, cx| this.start_save_snapshot(window, cx)),
                ))
                .into_any_element();
        };

        let auto = edit::auto_layout(&layout.name);
        let editable = auto.is_none();
        let draft = self.current_draft();
        let dirty = self.dirty(&layout.name);
        let query = self.filter_query.to_ascii_lowercase();

        let refs: Vec<&WindowEntry> = layout.windows.iter().collect();
        let live_match = restore::match_present(&refs, &self.live_clients);
        let matched_live: HashSet<usize> = live_match.iter().filter_map(|m| *m).collect();
        let unlisted_live: Vec<(usize, &Client)> = self
            .live_clients
            .iter()
            .enumerate()
            .filter(|(idx, c)| {
                c.mapped
                    && !c.hidden
                    && !matched_live.contains(idx)
                    && !self.config.is_ignored(&c.class)
                    && !self.config.is_title_ignored(&c.title)
            })
            .collect();

        // Distinguish matched open windows vs launchable missing windows
        let total_enabled = layout.windows.iter().filter(|w| !w.disabled).count();
        let open_enabled = layout
            .windows
            .iter()
            .enumerate()
            .filter(|(i, w)| !w.disabled && live_match.get(*i).copied().flatten().is_some())
            .count();
        let launchable: Vec<&WindowEntry> = layout
            .windows
            .iter()
            .filter(|w| restore::skip_reason(w).is_none())
            .collect();
        let launchable_present = restore::match_present(&launchable, &self.live_clients);
        let missing_launchable = launchable_present.iter().filter(|m| m.is_none()).count();
        let launchable_total = launchable.len();
        let all_open = total_enabled > 0 && open_enabled == total_enabled && missing_launchable == 0;
        let is_template =
            editable && !store::is_profile_layout(&layout.name) && layout.is_workspace_template();

        // All workspaces for the Hero overview strip (respecting selected_workspace when filtered).
        let mut all_by_ws: BTreeMap<WsKey, Vec<(usize, &WindowEntry)>> = BTreeMap::new();
        for (i, w) in layout.windows.iter().enumerate() {
            all_by_ws
                .entry(WsKey::from_window(w))
                .or_default()
                .push((i, w));
        }

        // Filtered workspaces for Grid/List views.
        let mut by_workspace: BTreeMap<WsKey, Vec<(usize, &WindowEntry)>> = BTreeMap::new();
        for (i, w) in layout.windows.iter().enumerate() {
            let ws_key = WsKey::from_window(w);
            if let Some(ws_filter) = &self.selected_workspace {
                if &ws_key != ws_filter {
                    continue;
                }
            }
            if !query.is_empty()
                && !w.class.to_ascii_lowercase().contains(&query)
                && !w.title.to_ascii_lowercase().contains(&query)
                && !layout.name.to_ascii_lowercase().contains(&query)
            {
                continue;
            }
            by_workspace.entry(ws_key).or_default().push((i, w));
        }

        // Physical left-to-right monitor order.
        let mut ordered_monitors: Vec<&MonitorInfo> = layout.monitors.iter().collect();
        ordered_monitors
            .sort_by(|a, b| (a.x, a.y, a.name.as_str()).cmp(&(b.x, b.y, b.name.as_str())));
        let mut monitor_order: Vec<String> =
            ordered_monitors.iter().map(|m| m.name.clone()).collect();
        for wins in all_by_ws.values() {
            let m = &wins[0].1.monitor;
            if !m.is_empty() && !monitor_order.iter().any(|n| n == m) {
                monitor_order.push(m.clone());
            }
        }
        if all_by_ws.values().any(|wins| wins[0].1.monitor.is_empty()) {
            monitor_order.push(String::new());
        }

        let display_title = metrics::friendly_layout_name(&layout.name, layout.saved_at);
        let saved_str = metrics::saved_phrase(layout.saved_at);

        // Contextual single primary CTA (matching Section 6 of the brief).
        #[derive(Clone, Copy)]
        enum PrimaryAction {
            SaveEdits,
            Busy,
            SwitchBack,
            Restore,
            OpenEmptyWs,
            CreateCopy,
            PreviewSwitch,
        }
        let primary_action = if self.restoring {
            PrimaryAction::Busy
        } else if dirty {
            PrimaryAction::SaveEdits
        } else if layout.name == store::PREVIOUS {
            PrimaryAction::SwitchBack
        } else if (self.restore_all && launchable_total > 0) || missing_launchable > 0 {
            PrimaryAction::Restore
        } else if is_template || self.selected_workspace.is_some() {
            PrimaryAction::OpenEmptyWs
        } else if auto.is_some() {
            PrimaryAction::CreateCopy
        } else {
            PrimaryAction::PreviewSwitch
        };

        let (primary_icon, primary_label): (&'static str, SharedString) = match primary_action {
            PrimaryAction::SaveEdits => ("✓", "Save changes".into()),
            PrimaryAction::Busy => ("⏳", "Working…".into()),
            PrimaryAction::SwitchBack => ("󰕌", "Switch back".into()),
            PrimaryAction::Restore => {
                if self.restore_all {
                    ("󰐊", format!("Launch all {launchable_total}").into())
                } else {
                    (
                        "󰐊",
                        if missing_launchable == 1 {
                            "Restore 1 window".into()
                        } else {
                            format!("Restore {missing_launchable} windows").into()
                        },
                    )
                }
            }
            PrimaryAction::OpenEmptyWs => ("+", "Open on empty WS".into()),
            PrimaryAction::CreateCopy => ("󰆏", "Create editable copy".into()),
            PrimaryAction::PreviewSwitch => ("󰯍", "Preview switch".into()),
        };

        // Currently selected window for the Docked Window Inspector.
        let selected_tile: Option<(usize, &WindowEntry)> = self
            .highlighted
            .as_ref()
            .filter(|(lname, _)| lname == &layout.name)
            .and_then(|(_, idx)| layout.windows.get(*idx).map(|w| (*idx, w)));

        let layout_name_owned = layout.name.clone();
        let can_open_empty_ws = is_template || self.selected_workspace.is_some();

        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            // 1. Fixed Session Header
            .child(
                div()
                    .w_full()
                    .flex_shrink_0()
                    .px(px(metrics::PAGE_PADDING))
                    .pt(px(20.))
                    .pb(px(14.))
                    .border_b_1()
                    .border_color(t.hairline())
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .truncate()
                                                    .text_ellipsis()
                                                    .text_size(px(22.))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(t.fg_bright)
                                                    .child(display_title),
                                            )
                                            .when(is_template, |d| {
                                                d.child(tinted_pill("ws template", t.cyan, t))
                                            })
                                            .when(dirty, |d| {
                                                d.child(tinted_pill("unsaved", t.yellow, t))
                                            }),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(6.))
                                            .text_xs()
                                            .child(
                                                div()
                                                    .text_color(if all_open {
                                                        t.green
                                                    } else if missing_launchable > 0 {
                                                        t.yellow
                                                    } else {
                                                        t.fg_dim
                                                    })
                                                    .child(if all_open {
                                                        "✓"
                                                    } else if missing_launchable > 0 {
                                                        "○"
                                                    } else {
                                                        "·"
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .text_color(t.fg_dim)
                                                    .child(if all_open {
                                                        format!(
                                                            "All {total_enabled} windows open · {saved_str}"
                                                        )
                                                    } else if missing_launchable > 0 {
                                                        format!(
                                                            "{open_enabled} of {total_enabled} open · {missing_launchable} missing · {saved_str}"
                                                        )
                                                    } else {
                                                        format!(
                                                            "{open_enabled} of {total_enabled} open · {saved_str}"
                                                        )
                                                    }),
                                            ),
                                    ),
                            )
                            // Right side: optional Discard when dirty + ONE filled primary button + `⋯` menu
                            .when(dirty, |d| {
                                d.child(button(
                                    "header-discard",
                                    "Discard",
                                    t,
                                    false,
                                    false,
                                    cx.listener(|this, _, window, cx| {
                                        this.discard_edits(window, cx)
                                    }),
                                ))
                            })
                            .child(
                                div()
                                    .id("header-primary-action")
                                    .flex_shrink_0()
                                    .px(px(14.))
                                    .py(px(8.))
                                    .rounded(px(metrics::RADIUS_MEDIUM))
                                    .bg(t.accent)
                                    .text_color(t.bg)
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .flex()
                                    .items_center()
                                    .gap(px(7.))
                                    .when(self.restoring, |d| d.opacity(0.55))
                                    .when(!self.restoring, |d| {
                                        d.cursor_pointer()
                                            .hover(|s| s.opacity(0.90))
                                            .on_click(cx.listener(
                                                move |this, _, window, cx| match primary_action {
                                                    PrimaryAction::SaveEdits => {
                                                        this.save_edits(window, cx)
                                                    }
                                                    PrimaryAction::Busy => {}
                                                    PrimaryAction::SwitchBack
                                                    | PrimaryAction::PreviewSwitch => {
                                                        this.request_switch_preview(cx)
                                                    }
                                                    PrimaryAction::Restore => {
                                                        this.restore_selected(cx)
                                                    }
                                                    PrimaryAction::OpenEmptyWs => {
                                                        this.open_selected_on_empty_ws(cx)
                                                    }
                                                    PrimaryAction::CreateCopy => this.keep_copy(cx),
                                                },
                                            ))
                                    })
                                    .child(div().text_xs().child(primary_icon))
                                    .child(primary_label),
                            )
                            .child(
                                div()
                                    .id("header-more-btn")
                                    .flex_shrink_0()
                                    .px(px(10.))
                                    .py(px(8.))
                                    .rounded(px(metrics::RADIUS_MEDIUM))
                                    .cursor_pointer()
                                    .bg(if self.header_menu_open {
                                        t.tint(t.fg, 0.14)
                                    } else {
                                        t.tint(t.fg, 0.0)
                                    })
                                    .text_color(t.fg)
                                    .hover(move |s| s.bg(t.tint(t.fg, 0.10)).text_color(t.fg_bright))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.header_menu_open = !this.header_menu_open;
                                        this.restore_options_open = false;
                                        cx.notify();
                                    }))
                                    .child("•••"),
                            ),
                    )
                    // Inline `⋯` secondary actions strip when open
                    .when(self.header_menu_open, |d| {
                        d.child(
                            div()
                                .w_full()
                                .pt_2()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(6.))
                                .when(auto.is_some(), |m| {
                                    m.child(small_button(
                                        "menu-copy",
                                        "Create editable copy",
                                        t,
                                        cx.listener(|this, _, _, cx| {
                                            this.header_menu_open = false;
                                            this.keep_copy(cx);
                                        }),
                                    ))
                                })
                                .when(editable, |m| {
                                    m.child(small_button(
                                        "menu-update-live",
                                        "Update from live session",
                                        t,
                                        cx.listener(|this, _, _, cx| {
                                            this.header_menu_open = false;
                                            this.update_selected_from_live(cx);
                                        }),
                                    ))
                                })
                                .when(can_open_empty_ws, |m| {
                                    m.child(small_button(
                                        "menu-empty-ws",
                                        "Open on empty workspace",
                                        t,
                                        cx.listener(|this, _, _, cx| {
                                            this.header_menu_open = false;
                                            this.open_selected_on_empty_ws(cx);
                                        }),
                                    ))
                                })
                                .when(launchable_total > 0, |m| {
                                    m.child(small_button(
                                        "menu-restore",
                                        if missing_launchable > 0 {
                                            "Restore missing"
                                        } else {
                                            "Launch all windows"
                                        },
                                        t,
                                        cx.listener(move |this, _, _, cx| {
                                            this.header_menu_open = false;
                                            if missing_launchable == 0 {
                                                this.restore_all = true;
                                            }
                                            this.restore_selected(cx);
                                        }),
                                    ))
                                })
                                .child(small_button(
                                    "menu-save-live",
                                    "Save current session…",
                                    t,
                                    cx.listener(|this, _, window, cx| {
                                        this.header_menu_open = false;
                                        this.start_save_snapshot(window, cx);
                                    }),
                                ))
                                .when(editable, |m| {
                                    m.child(small_button(
                                        "menu-rename",
                                        "Rename",
                                        t,
                                        cx.listener(|this, _, window, cx| {
                                            this.header_menu_open = false;
                                            this.start_rename(window, cx);
                                        }),
                                    ))
                                })
                                .child(small_button(
                                    "menu-delete",
                                    "Delete…",
                                    t,
                                    cx.listener(|this, _, window, cx| {
                                        this.header_menu_open = false;
                                        this.ask_delete(window, cx);
                                    }),
                                ))
                                .child(small_button(
                                    "menu-refresh",
                                    "Refresh",
                                    t,
                                    cx.listener(|this, _, _, cx| {
                                        this.header_menu_open = false;
                                        this.reload(cx);
                                    }),
                                )),
                        )
                    }),
            )
            // 2. Scrollable Workspace Canvas (Grid or List)
            .child(
                div()
                    .id("detail")
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        div()
                            .w_full()
                            .px(px(metrics::PAGE_PADDING))
                            .py(px(18.))
                            .flex()
                            .flex_col()
                            .gap(px(18.))
                            // Streaming restore progress banner
                            .when_some(self.restore_progress.as_ref(), |d, msg| {
                                d.child(
                                    div()
                                        .w_full()
                                        .px_3()
                                        .py_2()
                                        .rounded(px(metrics::RADIUS_MEDIUM))
                                        .bg(t.tint(t.accent, 0.14))
                                        .border_1()
                                        .border_color(t.tint(t.accent, 0.45))
                                        .text_xs()
                                        .text_color(t.fg_bright)
                                        .child(msg.clone()),
                                )
                            })
                            // Structured v0.8.0 restore outcome panel
                            .when_some(self.last_restore.as_ref(), |d, lr| {
                                d.child(self.restore_panel(lr, cx))
                            })
                            // Exception banner ONLY when watcher is stopped (healthy autosave stays quiet!)
                            .when(!self.watcher_running && layout.name == store::AUTO, |d| {
                                d.child(
                                    div()
                                        .w_full()
                                        .px_3()
                                        .py_2()
                                        .rounded(px(metrics::RADIUS_MEDIUM))
                                        .bg(t.tint(t.yellow, 0.12))
                                        .border_1()
                                        .border_color(t.tint(t.yellow, 0.48))
                                        .flex()
                                        .items_center()
                                        .gap_3()
                                        .child(
                                            div()
                                                .flex_1()
                                                .text_xs()
                                                .text_color(t.fg_bright)
                                                .child("Autosave watcher is stopped — your session is not being saved automatically."),
                                        )
                                        .child(button(
                                            "banner-restart-watcher",
                                            "Restart watcher",
                                            t,
                                            true,
                                            false,
                                            cx.listener(|this, _, _, cx| {
                                                this.restart_watcher_service(cx)
                                            }),
                                        )),
                                )
                            })
                            // Active workspace filter bar when filtered
                            .when(self.selected_workspace.is_some(), |d| {
                                let ws_lbl = self
                                    .selected_workspace
                                    .as_ref()
                                    .map(|ws| metrics::workspace_heading(ws.id, &ws.name))
                                    .unwrap_or_default();
                                d.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(t.fg_dim)
                                                .child(format!("Filtered to {ws_lbl}")),
                                        )
                                        .child(small_button(
                                            "clear-ws-filter",
                                            "Show all workspaces",
                                            t,
                                            cx.listener(|this, _, _, cx| {
                                                this.selected_workspace = None;
                                                cx.notify();
                                            }),
                                        )),
                                )
                            })
                            // GRID VIEW (default, matching reference)
                            .when(self.view_style == ViewStyle::Grid && !all_by_ws.is_empty(), |d| {
                                let avail_w = (viewport_w
                                    - metrics::SIDEBAR_WIDTH
                                    - 2.0 * metrics::PAGE_PADDING
                                    - 8.0)
                                    .max(180.0);
                                d.children(monitor_order.iter().enumerate().map(|(mon_idx, mon_name)| {
                                    let mon_info = layout
                                        .monitors
                                        .iter()
                                        .find(|m| m.name == *mon_name);
                                    let mon_ws: Vec<(&WsKey, &Vec<(usize, &WindowEntry)>)> =
                                        all_by_ws
                                            .iter()
                                            .filter(|(ws, wins)| {
                                                wins[0].1.monitor == *mon_name
                                                    && self
                                                        .selected_workspace
                                                        .as_ref()
                                                        .is_none_or(|f| f == *ws)
                                            })
                                            .collect();
                                    let res_label = mon_info.map(|m| {
                                        if (m.scale - 1.0).abs() > 0.01 {
                                            format!("{} × {} @ {:.2}×", m.width, m.height, m.scale)
                                                .replace("0×", "×")
                                                .replace(".×", "×")
                                        } else {
                                            format!("{} × {}", m.width, m.height)
                                        }
                                    });
                                    let disconnected = !mon_name.is_empty()
                                        && !self.live_monitors.is_empty()
                                        && !self.live_monitors.iter().any(|m| m == mon_name);
                                    let total_cards = mon_ws.len() + usize::from(editable);
                                    let (_cols, card_w) = metrics::responsive_grid(
                                        avail_w,
                                        total_cards,
                                        metrics::GRID_GAP,
                                    );

                                    div()
                                        .w_full()
                                        .flex()
                                        .flex_col()
                                        .gap(px(14.))
                                        // Monitor heading row (with Grid / List segmented toggle on first monitor)
                                        .child(
                                            div()
                                                .w_full()
                                                .flex()
                                                .items_center()
                                                .gap(px(8.))
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .text_color(if disconnected {
                                                            t.yellow
                                                        } else {
                                                            t.fg_dim
                                                        })
                                                        .child("󰍹"),
                                                )
                                                .child(
                                                    div()
                                                        .text_sm()
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(if disconnected {
                                                            t.fg_dim
                                                        } else {
                                                            t.fg_bright
                                                        })
                                                        .child(if mon_name.is_empty() {
                                                            "Display".to_string()
                                                        } else {
                                                            mon_name.clone()
                                                        }),
                                                )
                                                .when_some(res_label, |row, res| {
                                                    row.child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(t.fg_dim)
                                                            .child(res),
                                                    )
                                                })
                                                .when(disconnected, |row| {
                                                    row.child(tinted_pill(
                                                        "disconnected",
                                                        t.yellow,
                                                        t,
                                                    ))
                                                })
                                                .child(div().flex_1())
                                                .when(mon_idx == 0, |row| {
                                                    row.child(self.view_style_toggle(cx))
                                                }),
                                        )
                                        // Proportional workspace preview grid
                                        .child(
                                            div()
                                                .w_full()
                                                .flex()
                                                .flex_wrap()
                                                .gap(px(metrics::GRID_GAP))
                                                .when(mon_ws.is_empty() && !editable, |g| {
                                                    g.child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(t.fg_dim)
                                                            .child("No saved windows on this monitor"),
                                                    )
                                                })
                                                .children(mon_ws.iter().map(|&(ws, wins)| {
                                                    self.hero_workspace_card(
                                                        ws,
                                                        mon_info,
                                                        wins,
                                                        &live_match,
                                                        card_w,
                                                        cx,
                                                    )
                                                }))
                                                .when(editable, |g| {
                                                    let used_ws: HashSet<i32> = all_by_ws
                                                        .keys()
                                                        .filter(|k| k.id > 0)
                                                        .map(|k| k.id)
                                                        .collect();
                                                    let base_ws = mon_ws
                                                        .iter()
                                                        .map(|(ws, _)| ws.id)
                                                        .filter(|id| *id > 0)
                                                        .min()
                                                        .unwrap_or(1);
                                                    let mut next_ws = base_ws;
                                                    while used_ws.contains(&next_ws) {
                                                        next_ws += 1;
                                                    }
                                                    let next_ws_name = next_ws.to_string();
                                                    let target_mon = (!mon_name.is_empty())
                                                        .then(|| mon_name.clone());
                                                    let drop_id = (next_ws as i64 + 50_000) as u64;
                                                    g.child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .w(px(card_w))
                                                            .flex()
                                                            .flex_col()
                                                            .gap(px(8.))
                                                            .child(
                                                                div()
                                                                    .text_sm()
                                                                    .font_weight(FontWeight::SEMIBOLD)
                                                                    .text_color(t.fg_dim)
                                                                    .child(format!(
                                                                        "Workspace {next_ws}"
                                                                    )),
                                                            )
                                                            .child(
                                                                div()
                                                                    .id(ElementId::NamedInteger(
                                                                        "hero-new-ws".into(),
                                                                        drop_id,
                                                                    ))
                                                                    .w(px(card_w))
                                                                    .h(px(120.))
                                                                    .rounded(px(
                                                                        metrics::RADIUS_MEDIUM,
                                                                    ))
                                                                    .bg(t.tint(t.fg, 0.03))
                                                                    .border_1()
                                                                    .border_color(t.hairline())
                                                                    .flex()
                                                                    .flex_col()
                                                                    .items_center()
                                                                    .justify_center()
                                                                    .gap_1()
                                                                    .drag_over::<DraggedTile>(
                                                                        move |style, _, _, _| {
                                                                            style
                                                                                .border_color(
                                                                                    t.accent,
                                                                                )
                                                                                .bg(t.tint(
                                                                                    t.accent,
                                                                                    0.14,
                                                                                ))
                                                                        },
                                                                    )
                                                                    .on_drop::<DraggedTile>(
                                                                        cx.listener(
                                                                            move |this,
                                                                                  drag,
                                                                                  _,
                                                                                  cx| {
                                                                                this.move_tile_to_workspace(
                                                                                    drag,
                                                                                    next_ws,
                                                                                    &next_ws_name,
                                                                                    target_mon
                                                                                        .as_deref(),
                                                                                    cx,
                                                                                );
                                                                            },
                                                                        ),
                                                                    )
                                                                    .child(
                                                                        div()
                                                                            .text_base()
                                                                            .text_color(t.fg_dim)
                                                                            .child("+"),
                                                                    )
                                                                    .child(
                                                                        div()
                                                                            .text_xs()
                                                                            .text_color(t.fg_dim)
                                                                            .child(
                                                                                "Drop window here",
                                                                            ),
                                                                    ),
                                                            ),
                                                    )
                                                }),
                                        )
                                }))
                            })
                            // LIST VIEW (same content area, preserving filter & selection + hooks + unlisted live)
                            .when(self.view_style == ViewStyle::List, |d| {
                                d.child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(t.fg_dim)
                                                .child(format!(
                                                    "{} WINDOW(S)",
                                                    layout.windows.len()
                                                )),
                                        )
                                        .child(self.view_style_toggle(cx)),
                                )
                                // Per-layout hooks (`on_enter` / `on_leave`)
                                .when(
                                    editable
                                        || layout.on_enter.is_some()
                                        || layout.on_leave.is_some(),
                                    |d| {
                                        let editing_enter = matches!(
                                            &self.editing,
                                            Some(Editing::HookEnter { layout: n }) if n == &layout_name_owned
                                        );
                                        let editing_leave = matches!(
                                            &self.editing,
                                            Some(Editing::HookLeave { layout: n }) if n == &layout_name_owned
                                        );
                                        let has_enter = layout.on_enter.is_some();
                                        let has_leave = layout.on_leave.is_some();
                                        d.child(
                                            div()
                                                .w_full()
                                                .px_3()
                                                .py_2()
                                                .rounded(px(metrics::RADIUS_MEDIUM))
                                                .bg(t.bg_light)
                                                .flex()
                                                .flex_col()
                                                .gap_2()
                                                .child(
                                                    div()
                                                        .flex()
                                                        .items_center()
                                                        .gap_2()
                                                        .child(
                                                            div()
                                                                .text_xs()
                                                                .font_weight(FontWeight::SEMIBOLD)
                                                                .text_color(t.fg_dim)
                                                                .child("LAYOUT HOOKS"),
                                                        )
                                                        .child(div().flex_1())
                                                        .when(editable && !editing_enter, |d| {
                                                            d.child(small_button(
                                                                "edit-hook-enter",
                                                                if has_enter {
                                                                    "Edit on_enter"
                                                                } else {
                                                                    "+ on_enter"
                                                                },
                                                                t,
                                                                cx.listener(|this, _, window, cx| {
                                                                    this.start_hook_edit(
                                                                        true, window, cx,
                                                                    )
                                                                }),
                                                            ))
                                                        })
                                                        .when(editable && !editing_leave, |d| {
                                                            d.child(small_button(
                                                                "edit-hook-leave",
                                                                if has_leave {
                                                                    "Edit on_leave"
                                                                } else {
                                                                    "+ on_leave"
                                                                },
                                                                t,
                                                                cx.listener(|this, _, window, cx| {
                                                                    this.start_hook_edit(
                                                                        false, window, cx,
                                                                    )
                                                                }),
                                                            ))
                                                        }),
                                                )
                                                .when(editing_enter || editing_leave, |d| {
                                                    let lbl = if editing_enter {
                                                        "on_enter:"
                                                    } else {
                                                        "on_leave:"
                                                    };
                                                    d.child(
                                                        div()
                                                            .flex()
                                                            .items_center()
                                                            .gap_2()
                                                            .child(
                                                                div()
                                                                    .font_family("monospace")
                                                                    .text_xs()
                                                                    .text_color(t.accent)
                                                                    .child(lbl),
                                                            )
                                                            .child(input_box(
                                                                t,
                                                                self.input.clone(),
                                                            ))
                                                            .child(small_button(
                                                                "hook-apply",
                                                                "Apply",
                                                                t,
                                                                cx.listener(|this, _, window, cx| {
                                                                    this.submit_input(window, cx)
                                                                }),
                                                            ))
                                                            .child(small_button(
                                                                "hook-cancel",
                                                                "Cancel",
                                                                t,
                                                                cx.listener(|this, _, window, cx| {
                                                                    this.cancel_edit(window, cx)
                                                                }),
                                                            )),
                                                    )
                                                })
                                                .when_some(
                                                    layout
                                                        .on_enter
                                                        .as_ref()
                                                        .filter(|_| !editing_enter),
                                                    |d, cmd| {
                                                        d.child(
                                                            div()
                                                                .flex()
                                                                .items_center()
                                                                .gap_2()
                                                                .child(tinted_pill(
                                                                    "on_enter", t.green, t,
                                                                ))
                                                                .child(
                                                                    div()
                                                                        .flex_1()
                                                                        .min_w_0()
                                                                        .truncate()
                                                                        .text_ellipsis()
                                                                        .font_family("monospace")
                                                                        .text_xs()
                                                                        .text_color(t.fg_bright)
                                                                        .child(cmd.clone()),
                                                                )
                                                                .when(editable, |d| {
                                                                    d.child(small_button(
                                                                        "clear-hook-enter",
                                                                        "×",
                                                                        t,
                                                                        cx.listener(
                                                                            |this, _, _, cx| {
                                                                                this.clear_hook(
                                                                                    true, cx,
                                                                                )
                                                                            },
                                                                        ),
                                                                    ))
                                                                }),
                                                        )
                                                    },
                                                )
                                                .when_some(
                                                    layout
                                                        .on_leave
                                                        .as_ref()
                                                        .filter(|_| !editing_leave),
                                                    |d, cmd| {
                                                        d.child(
                                                            div()
                                                                .flex()
                                                                .items_center()
                                                                .gap_2()
                                                                .child(tinted_pill(
                                                                    "on_leave", t.yellow, t,
                                                                ))
                                                                .child(
                                                                    div()
                                                                        .flex_1()
                                                                        .min_w_0()
                                                                        .truncate()
                                                                        .text_ellipsis()
                                                                        .font_family("monospace")
                                                                        .text_xs()
                                                                        .text_color(t.fg_bright)
                                                                        .child(cmd.clone()),
                                                                )
                                                                .when(editable, |d| {
                                                                    d.child(small_button(
                                                                        "clear-hook-leave",
                                                                        "×",
                                                                        t,
                                                                        cx.listener(
                                                                            |this, _, _, cx| {
                                                                                this.clear_hook(
                                                                                    false, cx,
                                                                                )
                                                                            },
                                                                        ),
                                                                    ))
                                                                }),
                                                        )
                                                    },
                                                ),
                                        )
                                    },
                                )
                                // Per-workspace window list rows
                                .children(by_workspace.into_iter().map(|(ws, windows)| {
                                    let first = windows[0].1;
                                    let ws_title = metrics::workspace_heading(ws.id, &first.workspace_name);
                                    let layout_mode = windows
                                        .iter()
                                        .find_map(|(_, w)| w.tiled_layout.as_deref())
                                        .unwrap_or("");
                                    let mon_name = first.monitor.clone();
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_2()
                                                .pt_1()
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .font_weight(FontWeight::SEMIBOLD)
                                                        .text_color(t.fg_bright)
                                                        .child(ws_title),
                                                )
                                                .when(!layout_mode.is_empty(), |d| {
                                                    d.child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(t.fg_dim)
                                                            .child(format!("· {layout_mode}")),
                                                    )
                                                })
                                                .when(!mon_name.is_empty(), |d| {
                                                    d.child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(t.fg_dim)
                                                            .child(format!("· {mon_name}")),
                                                    )
                                                }),
                                        )
                                        .children(windows.into_iter().map(|(i, w)| {
                                            let changed =
                                                draft.is_some_and(|d| d.window_changed(i));
                                            let live_client = live_match
                                                .get(i)
                                                .copied()
                                                .flatten()
                                                .and_then(|idx| self.live_clients.get(idx));
                                            self.window_row(i, w, editable, changed, live_client, cx)
                                        }))
                                }))
                                // Unlisted live windows section
                                .when(!unlisted_live.is_empty(), |d| {
                                    d.child(
                                        div()
                                            .w_full()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .gap_2()
                                            .pt_3()
                                            .border_t_1()
                                            .border_color(t.hairline())
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(t.fg_dim)
                                                    .child(format!(
                                                        "OPEN NOW, NOT IN THIS LAYOUT ({})",
                                                        unlisted_live.len()
                                                    )),
                                            )
                                            .children(unlisted_live.into_iter().map(|(cidx, c)| {
                                                let resolved =
                                                    self.icon_catalog.resolve_class(&c.class);
                                                div()
                                                    .w_full()
                                                    .min_w_0()
                                                    .flex()
                                                    .items_center()
                                                    .gap_2()
                                                    .px_3()
                                                    .py_2()
                                                    .rounded(px(metrics::RADIUS_MEDIUM))
                                                    .bg(t.bg_light)
                                                    .child(render_app_icon(
                                                        &resolved, 18.0, 14.0, t,
                                                    ))
                                                    .child(
                                                        div()
                                                            .max_w(px(190.))
                                                            .flex_shrink_0()
                                                            .overflow_hidden()
                                                            .whitespace_nowrap()
                                                            .text_xs()
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(t.fg_bright)
                                                            .child(elide_chars(&c.class, 24)),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .truncate()
                                                            .text_ellipsis()
                                                            .text_xs()
                                                            .text_color(t.fg_dim)
                                                            .child(c.title.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(t.fg_dim)
                                                            .child(format!(
                                                                "WS {}",
                                                                c.workspace.name
                                                            )),
                                                    )
                                                    .when(editable, |d| {
                                                        d.child(small_button(
                                                            ElementId::NamedInteger(
                                                                "add-live".into(),
                                                                cidx as u64,
                                                            ),
                                                            "+ Add",
                                                            t,
                                                            cx.listener(move |this, _, _, cx| {
                                                                this.add_live_client(cidx, cx)
                                                            }),
                                                        ))
                                                    })
                                            })),
                                    )
                                })
                            }),
                    ),
            )
            // 3. Docked Window Inspector (always visible below the grid when a window is selected!)
            .when_some(selected_tile, |d, (idx, w)| {
                let is_open = live_match.get(idx).copied().flatten().is_some();
                let changed = draft.is_some_and(|d| d.window_changed(idx));
                d.child(self.docked_inspector(idx, w, editable, is_open, changed, cx))
            })
            .into_any_element()
    }

    fn view_style_toggle(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let is_grid = self.view_style == ViewStyle::Grid;
        div()
            .flex_shrink_0()
            .flex()
            .items_center()
            .p(px(2.))
            .rounded(px(6.))
            .bg(t.bg_dark)
            .border_1()
            .border_color(t.hairline())
            .child(
                div()
                    .id("view-grid")
                    .px(px(8.))
                    .py(px(3.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .text_xs()
                    .bg(if is_grid {
                        t.tint(t.fg, 0.14)
                    } else {
                        t.tint(t.bg_dark, 0.0)
                    })
                    .text_color(if is_grid { t.fg_bright } else { t.fg_dim })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.view_style = ViewStyle::Grid;
                        cx.notify();
                    }))
                    .child("󰕰"),
            )
            .child(
                div()
                    .id("view-list")
                    .px(px(8.))
                    .py(px(3.))
                    .rounded(px(4.))
                    .cursor_pointer()
                    .text_xs()
                    .bg(if !is_grid {
                        t.tint(t.fg, 0.14)
                    } else {
                        t.tint(t.bg_dark, 0.0)
                    })
                    .text_color(if !is_grid { t.fg_bright } else { t.fg_dim })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.view_style = ViewStyle::List;
                        cx.notify();
                    }))
                    .child("󰒺"),
            )
    }

    /// Docked window inspector anchored below the scrollable workspace canvas so
    /// clicking any tile reveals its state and details immediately without scrolling.
    fn docked_inspector(
        &self,
        i: usize,
        w: &WindowEntry,
        editable: bool,
        is_open: bool,
        changed: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme;
        let resolved = self.icon_catalog.resolve_window(w);
        let display_name = resolved.short_label(w);
        let ws_label = metrics::workspace_heading(w.workspace_id, &w.workspace_name);
        let state_mode = if w.floating { "Floating" } else { "Tiled" };
        let mut meta_parts = vec![ws_label];
        if !w.monitor.is_empty() {
            meta_parts.push(w.monitor.clone());
        }
        meta_parts.push(state_mode.into());
        if !w.floating {
            if let Some(mode) = w.tiled_layout.as_deref().filter(|m| !m.is_empty()) {
                meta_parts.push(mode.into());
            }
        }
        let meta_line = meta_parts.join("  ·  ");
        let (status_col, status_text) = if w.disabled {
            (t.fg_dim, "Disabled")
        } else if is_open {
            (t.green, "Open")
        } else {
            (t.yellow, "Missing")
        };

        let editing_cmd = matches!(
            &self.editing,
            Some(Editing::Command { layout, index })
                if self.selected_name().as_deref() == Some(layout.as_str()) && *index == i
        );
        let cmd_preview = w
            .shell_command()
            .unwrap_or_else(|| "(no launch command)".into());
        let strategy = w.launch.strategy().as_str();
        let can_shift_ws = !is_special_ws(w.workspace_id, &w.workspace_name);
        let has_desktop = w
            .launch
            .desktop
            .as_ref()
            .is_some_and(|d| d.shell_command().is_some());
        let desktop_on = w.launch.desktop.as_ref().is_some_and(|d| d.relaunch);

        div()
            .w_full()
            .flex_shrink_0()
            .px(px(metrics::PAGE_PADDING))
            .py(px(12.))
            .bg(t.bg)
            .border_t_1()
            .border_color(t.hairline())
            .flex()
            .flex_col()
            .gap(px(10.))
            // Compact summary row (matching reference screen 1:1)
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(render_app_icon(&resolved, 28.0, 22.0, t))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .truncate()
                                            .text_ellipsis()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(t.fg_bright)
                                            .child(display_name.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .flex()
                                            .items_center()
                                            .gap(px(5.))
                                            .child(
                                                div()
                                                    .w(px(6.))
                                                    .h(px(6.))
                                                    .rounded_full()
                                                    .bg(status_col),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(t.fg)
                                                    .child(status_text),
                                            ),
                                    )
                                    .when(changed, |d| {
                                        d.child(tinted_pill("edited", t.yellow, t))
                                    }),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_ellipsis()
                                    .text_xs()
                                    .text_color(t.fg_dim)
                                    .child(meta_line),
                            ),
                    )
                    .child(
                        div()
                            .id("inspector-toggle-details")
                            .flex_shrink_0()
                            .px(px(8.))
                            .py(px(4.))
                            .rounded(px(6.))
                            .cursor_pointer()
                            .text_xs()
                            .text_color(t.fg)
                            .hover(move |s| s.bg(t.tint(t.fg, 0.08)).text_color(t.fg_bright))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.inspector_expanded = !this.inspector_expanded;
                                cx.notify();
                            }))
                            .child(if self.inspector_expanded {
                                "Hide details  ▾"
                            } else {
                                "Window details  ›"
                            }),
                    )
                    .child(
                        div()
                            .id("inspector-close")
                            .flex_shrink_0()
                            .px(px(6.))
                            .py(px(4.))
                            .rounded(px(6.))
                            .cursor_pointer()
                            .text_sm()
                            .text_color(t.fg_dim)
                            .hover(move |s| s.bg(t.tint(t.fg, 0.08)).text_color(t.fg_bright))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.highlighted = None;
                                this.inspector_expanded = false;
                                cx.notify();
                            }))
                            .child("×"),
                    ),
            )
            // Expanded details & edit controls
            .when(self.inspector_expanded || editing_cmd, |d| {
                d.child(
                    div()
                        .w_full()
                        .p(px(10.))
                        .rounded(px(metrics::RADIUS_MEDIUM))
                        .bg(t.bg_light)
                        .flex()
                        .flex_col()
                        .gap(px(8.))
                        .when(!w.title.is_empty() && w.title != display_name, |b| {
                            b.child(
                                div()
                                    .truncate()
                                    .text_ellipsis()
                                    .text_xs()
                                    .text_color(t.fg_bright)
                                    .child(format!("Title: {}", w.title)),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(t.fg_dim)
                                        .child(format!("Class: {}  ·  Strategy: {strategy}", w.class)),
                                )
                                .when_some(w.launch.effective_cwd(), |r, cwd| {
                                    r.child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_ellipsis()
                                            .text_xs()
                                            .text_color(t.fg_dim)
                                            .child(format!("·  Dir: {}", shorten_home(cwd))),
                                    )
                                }),
                        )
                        .child(if editing_cmd {
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(input_box(t, self.input.clone()))
                                .child(small_button(
                                    "insp-cmd-apply",
                                    "Apply",
                                    t,
                                    cx.listener(|this, _, window, cx| {
                                        this.submit_input(window, cx)
                                    }),
                                ))
                                .child(small_button(
                                    "insp-cmd-cancel",
                                    "Cancel",
                                    t,
                                    cx.listener(|this, _, window, cx| {
                                        this.cancel_edit(window, cx)
                                    }),
                                ))
                                .into_any_element()
                        } else {
                            div()
                                .w_full()
                                .px_2()
                                .py_1()
                                .rounded(px(4.))
                                .bg(t.bg_dark)
                                .font_family("monospace")
                                .text_xs()
                                .text_color(t.fg)
                                .truncate()
                                .text_ellipsis()
                                .child(cmd_preview)
                                .into_any_element()
                        })
                        .child(if editable {
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(px(6.))
                                .when(can_shift_ws, |c| {
                                    c.child(small_button(
                                        "insp-ws-dec",
                                        "WS −",
                                        t,
                                        cx.listener(move |this, _, _, cx| {
                                            this.shift_window_workspace(i, -1, cx)
                                        }),
                                    ))
                                    .child(small_button(
                                        "insp-ws-inc",
                                        "WS +",
                                        t,
                                        cx.listener(move |this, _, _, cx| {
                                            this.shift_window_workspace(i, 1, cx)
                                        }),
                                    ))
                                })
                                .child(small_button(
                                    "insp-float",
                                    if w.floating { "Make tiled" } else { "Make floating" },
                                    t,
                                    cx.listener(move |this, _, _, cx| {
                                        this.toggle_window_floating(i, cx)
                                    }),
                                ))
                                .child(small_button(
                                    "insp-pin",
                                    if w.pinned { "Unpin" } else { "Pin" },
                                    t,
                                    cx.listener(move |this, _, _, cx| {
                                        this.toggle_window_pinned(i, cx)
                                    }),
                                ))
                                .when(has_desktop, |c| {
                                    c.child(small_button(
                                        "insp-desktop",
                                        if desktop_on {
                                            "Use raw argv"
                                        } else {
                                            "Use desktop entry"
                                        },
                                        t,
                                        cx.listener(move |this, _, _, cx| {
                                            this.toggle_window_desktop_relaunch(i, cx)
                                        }),
                                    ))
                                })
                                .child(small_button(
                                    "insp-edit-cmd",
                                    "Edit command",
                                    t,
                                    cx.listener(move |this, _, window, cx| {
                                        this.start_edit_command(i, window, cx)
                                    }),
                                ))
                                .child(small_button(
                                    "insp-disable",
                                    if w.disabled { "Enable" } else { "Disable" },
                                    t,
                                    cx.listener(move |this, _, _, cx| {
                                        this.toggle_disabled(i, cx)
                                    }),
                                ))
                                .child(small_button(
                                    "insp-remove",
                                    "Remove",
                                    t,
                                    cx.listener(move |this, _, _, cx| {
                                        this.highlighted = None;
                                        this.inspector_expanded = false;
                                        this.remove_window(i, cx);
                                    }),
                                ))
                                .into_any_element()
                        } else {
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(t.fg_dim)
                                        .child("Automatic snapshots are read-only."),
                                )
                                .child(small_button(
                                    "insp-copy-editable",
                                    "Create editable copy",
                                    t,
                                    cx.listener(|this, _, _, cx| this.keep_copy(cx)),
                                ))
                                .into_any_element()
                        }),
                )
            })
            .into_any_element()
    }

    fn settings_view(&self, cx: &mut Context<Self>) -> AnyElement {
        self.render_settings(cx)
    }

    fn restore_panel(&self, lr: &LastRestore, cx: &mut Context<Self>) -> AnyElement {
        use encore::restore::WindowOutcomeState;

        let t = self.theme;
        let tone = |tone: report::Tone| match tone {
            report::Tone::Good => t.green,
            report::Tone::Plain => t.fg,
            report::Tone::Warn => t.yellow,
            report::Tone::Bad => t.red,
        };
        let mut placed_n = 0usize;
        let mut pending_n = 0usize;
        let mut failed_n = 0usize;
        let mut skipped_n = 0usize;
        for o in &lr.outcomes {
            match o.state {
                WindowOutcomeState::Placed | WindowOutcomeState::Mapped => placed_n += 1,
                WindowOutcomeState::PendingMapping | WindowOutcomeState::DispatchAccepted => {
                    pending_n += 1
                }
                WindowOutcomeState::ProcessFailed | WindowOutcomeState::PlacementFailed => {
                    failed_n += 1
                }
                WindowOutcomeState::Skipped | WindowOutcomeState::Planned => skipped_n += 1,
            }
        }
        let panel_border = if lr.result.is_err() || failed_n > 0 {
            t.tint(t.red, 0.55)
        } else if pending_n > 0 {
            t.tint(t.yellow, 0.55)
        } else if placed_n > 0 {
            t.tint(t.green, 0.45)
        } else {
            t.hairline()
        };

        // Structured promo-style per-window outcome rows (ordered most urgent first).
        let outcome_rows: Option<AnyElement> = if !lr.outcomes.is_empty() {
            let mut ordered: Vec<&encore::restore::WindowOutcome> = lr.outcomes.iter().collect();
            ordered.sort_by_key(|o| match o.state {
                WindowOutcomeState::ProcessFailed | WindowOutcomeState::PlacementFailed => 0,
                WindowOutcomeState::PendingMapping | WindowOutcomeState::DispatchAccepted => 1,
                WindowOutcomeState::Placed | WindowOutcomeState::Mapped => 2,
                WindowOutcomeState::Planned | WindowOutcomeState::Skipped => 3,
            });
            Some(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.))
                    .children(ordered.into_iter().map(|o| {
                        let (dot_col, badge_text, badge_col) = match o.state {
                            WindowOutcomeState::ProcessFailed => {
                                let tag = if !o.missing_libraries.is_empty() {
                                    format!("✗ missing {}", o.missing_libraries[0])
                                } else {
                                    match o.error_category.as_deref() {
                                        Some("executable_not_found") => "✗ not found".into(),
                                        Some("permission_denied") => "✗ permission".into(),
                                        Some("dispatch_error") => "✗ dispatch".into(),
                                        _ => "✗ failed".into(),
                                    }
                                };
                                (t.red, tag, t.red)
                            }
                            WindowOutcomeState::PlacementFailed => {
                                (t.red, "✗ placement".into(), t.red)
                            }
                            WindowOutcomeState::PendingMapping => {
                                (t.yellow, "⏳ watching late arrival".into(), t.yellow)
                            }
                            WindowOutcomeState::DispatchAccepted => {
                                (t.cyan, "launched".into(), t.cyan)
                            }
                            WindowOutcomeState::Placed | WindowOutcomeState::Mapped => {
                                (t.green, "✓ placed".into(), t.green)
                            }
                            WindowOutcomeState::Planned => (t.accent, "planned".into(), t.accent),
                            WindowOutcomeState::Skipped => {
                                let tag = match o.skip_reason.as_deref() {
                                    Some("already_open") => "already open".into(),
                                    Some("disabled") => "disabled".into(),
                                    Some("shared_process") => "shared process".into(),
                                    Some("agent_desktop") => "agent desktop".into(),
                                    _ => "skipped".into(),
                                };
                                (t.fg_dim, tag, t.fg_dim)
                            }
                        };
                        let show_strat = matches!(
                            o.launch_strategy.as_str(),
                            "desktop" | "desktop_fallback" | "override" | "new_window" | "browser_self_reopen"
                        );
                        div()
                            .w_full()
                            .px(px(8.))
                            .py(px(5.))
                            .rounded_md()
                            .bg(t.bg_light)
                            .border_1()
                            .border_color(if matches!(
                                o.state,
                                WindowOutcomeState::ProcessFailed
                                    | WindowOutcomeState::PlacementFailed
                            ) {
                                t.tint(t.red, 0.45)
                            } else {
                                t.hairline()
                            })
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .child(
                                div()
                                    .w_full()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .w(px(6.))
                                            .h(px(6.))
                                            .flex_shrink_0()
                                            .rounded_full()
                                            .bg(dot_col),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_ellipsis()
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(t.fg_bright)
                                            .child(o.class.clone()),
                                    )
                                    .child(tinted_pill(
                                        format!("WS {}", o.workspace),
                                        t.fg_dim,
                                        t,
                                    ))
                                    .when(show_strat, |d| {
                                        d.child(tinted_pill(
                                            o.launch_strategy.replace('_', " "),
                                            if o.launch_strategy == "desktop_fallback" {
                                                t.cyan
                                            } else {
                                                t.accent
                                            },
                                            t,
                                        ))
                                    })
                                    .child(tinted_pill(badge_text, badge_col, t)),
                            )
                            .when_some(o.detail.as_ref(), |d, detail| {
                                d.child(
                                    div()
                                        .pl(px(14.))
                                        .text_xs()
                                        .text_color(if matches!(
                                            o.state,
                                            WindowOutcomeState::ProcessFailed
                                                | WindowOutcomeState::PlacementFailed
                                        ) {
                                            t.yellow
                                        } else {
                                            t.fg_dim
                                        })
                                        .child(detail.clone()),
                                )
                            })
                    }))
                    .into_any_element(),
            )
        } else {
            None
        };

        let extra_sections = match &lr.result {
            Err(e) => Some(
                div()
                    .text_xs()
                    .text_color(t.red)
                    .child(e.clone())
                    .into_any_element(),
            ),
            Ok(sections) if sections.is_empty() && outcome_rows.is_none() => Some(
                div()
                    .text_xs()
                    .text_color(t.fg_dim)
                    .child("Nothing to do.")
                    .into_any_element(),
            ),
            Ok(sections) => {
                // When structured outcome rows are shown, keep tiling/group/note/profile
                // sections cleanly visible without duplicating launched/skipped lines.
                let filtered: Vec<&report::Section> = if outcome_rows.is_some() {
                    sections
                        .iter()
                        .filter(|s| {
                            !s.title.starts_with("Launched (")
                                && !s.title.starts_with("Not launched (")
                                && !s.title.starts_with("Moved to their workspace (")
                                && !s.title.starts_with("Still waiting to map (")
                                && !s.title.starts_with("Failed (")
                        })
                        .collect()
                } else {
                    sections.iter().collect()
                };
                (!filtered.is_empty()).then(|| {
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .pt(px(2.))
                        .children(filtered.into_iter().map(|s| {
                            div()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(tone(s.tone))
                                        .font_weight(FontWeight::BOLD)
                                        .child(s.title.clone()),
                                )
                                .children(s.items.iter().map(|item| {
                                    div()
                                        .pl_2()
                                        .text_xs()
                                        .text_color(t.fg_dim)
                                        .child(item.clone())
                                }))
                        }))
                        .into_any_element()
                })
            }
        };

        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_2()
            .px_3()
            .py_3()
            .rounded_lg()
            .bg(t.bg_dark)
            .border_1()
            .border_color(panel_border)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_ellipsis()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.fg_bright)
                            .child(format!("Last restore: `{}` at {}", lr.layout, lr.at)),
                    )
                    .when(placed_n > 0, |d| {
                        d.child(tinted_pill(format!("✓ {placed_n} placed"), t.green, t))
                    })
                    .when(pending_n > 0, |d| {
                        d.child(tinted_pill(format!("⏳ {pending_n} pending"), t.yellow, t))
                    })
                    .when(failed_n > 0, |d| {
                        d.child(tinted_pill(format!("✗ {failed_n} failed"), t.red, t))
                    })
                    .when(skipped_n > 0, |d| {
                        d.child(tinted_pill(format!("{skipped_n} skipped"), t.fg_dim, t))
                    })
                    .when(failed_n > 0 || lr.result.is_err(), |d| {
                        let layout_for_ai = lr.layout.clone();
                        let summary_for_ai: String = lr
                            .outcomes
                            .iter()
                            .filter(|o| {
                                matches!(
                                    o.state,
                                    WindowOutcomeState::ProcessFailed
                                        | WindowOutcomeState::PlacementFailed
                                )
                            })
                            .take(4)
                            .map(|o| {
                                let cat = o.error_category.as_deref().unwrap_or("failed");
                                if o.missing_libraries.is_empty() {
                                    format!("{} ({cat})", o.class)
                                } else {
                                    format!(
                                        "{} ({cat}: {})",
                                        o.class,
                                        o.missing_libraries.join(", ")
                                    )
                                }
                            })
                            .collect::<Vec<_>>()
                            .join("; ");
                        let prompt = if summary_for_ai.is_empty() {
                            format!(
                                "Diagnose and help fix the failed Encore restore of layout `{layout_for_ai}`. Run `encore doctor` and inspect `encore restore {layout_for_ai} --dry-run --json`."
                            )
                        } else {
                            format!(
                                "Diagnose and help fix these failed Encore restore entries in `{layout_for_ai}`: {summary_for_ai}. Inspect `encore restore {layout_for_ai} --dry-run --json` and suggest config.toml changes (`desktop_relaunch`, `app_capture_env`, or `desktop_fallback_on_loader_error`) if appropriate."
                            )
                        };
                        d.child(
                            div()
                                .id("fix-restore-with-ai")
                                .flex_shrink_0()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .px(px(8.))
                                .py(px(2.))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(t.tint(t.accent, 0.18))
                                .border_1()
                                .border_color(t.tint(t.accent, 0.55))
                                .text_color(t.accent)
                                .hover(move |s| s.bg(t.accent).text_color(t.bg))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.launch_agent_helper(Some(&prompt), cx)
                                }))
                                .child("✦ Fix with AI"),
                        )
                    })
                    .child(small_button(
                        "dismiss-report",
                        "Dismiss",
                        t,
                        cx.listener(|this, _, _, cx| {
                            this.last_restore = None;
                            cx.notify();
                        }),
                    )),
            )
            .when_some(outcome_rows, |d, rows| d.child(rows))
            .when_some(lr.pending_tx.as_ref(), |d, tx| {
                d.child(
                    div()
                        .w_full()
                        .px(px(8.))
                        .py(px(5.))
                        .rounded_md()
                        .bg(t.tint(t.yellow, 0.12))
                        .border_1()
                        .border_color(t.tint(t.yellow, 0.42))
                        .text_xs()
                        .text_color(t.yellow)
                        .child(format!(
                            "⏳ Watcher tracking {} late arrival(s) · {}",
                            tx.unresolved_entries.len(),
                            tx.transaction_id
                        )),
                )
            })
            .when_some(extra_sections, |d, sec| d.child(sec))
            .into_any_element()
    }

    /// Clean 2-line app card with a left category icon badge, translucent
    /// status pills, monospace expandable command strip, and a collapsible
    /// `Edit ▾` inspector drawer.
    fn window_row(
        &self,
        i: usize,
        w: &WindowEntry,
        editable: bool,
        changed: bool,
        live_client: Option<&Client>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme;
        let how = describe::how(w);
        let command = describe::command(w);
        let resolved = self.icon_catalog.resolve_window(w);
        let cat_color = resolved.visual.color(t);
        let name = self.selected_name().unwrap_or_default();
        let editing_cmd = self.editing.as_ref().is_some_and(|e| {
            *e == Editing::Command {
                layout: name.clone(),
                index: i,
            }
        });
        let expanded = self.expanded.contains(&(name.clone(), i));
        let inspecting = editable && (self.inspecting.contains(&(name.clone(), i)) || editing_cmd);
        let highlighted = self.highlighted.as_ref() == Some(&(name, i));

        let fg_to_allow: Option<String> = w.launch.terminal.as_ref().and_then(|term| {
            let fg = term.foreground.as_ref()?;
            (!term.relaunch_foreground && !self.config.relaunch_foreground.contains(&fg.name))
                .then(|| fg.name.clone())
        });
        let has_terminal_fg = w
            .launch
            .terminal
            .as_ref()
            .is_some_and(|term| term.foreground.is_some());
        let term_relaunch_on = w
            .launch
            .terminal
            .as_ref()
            .is_some_and(|term| term.relaunch_foreground);
        let has_desktop = w.launch.desktop.is_some();
        let desktop_relaunch_on = w.launch.desktop.as_ref().is_some_and(|d| d.relaunch);

        let fs_label = match w.fullscreen {
            1 => "maximized",
            2 | 3 => "fullscreen",
            _ => "normal",
        };
        let headline = if w.title.is_empty() {
            resolved
                .display_name
                .clone()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| w.class.clone())
        } else {
            w.title.clone()
        };

        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(if highlighted {
                t.tint(t.accent, 0.14)
            } else {
                t.bg_light
            })
            .border_1()
            .border_color(if highlighted {
                t.accent
            } else if changed {
                t.tint(t.yellow, 0.65)
            } else {
                t.hairline()
            })
            .when(w.disabled, |d| d.opacity(0.55))
            // Main 2-line content row with icon badge on the left
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .items_start()
                    .gap_3()
                    // App icon badge (real XDG SVG/PNG icon with Nerd Font fallback)
                    .child(
                        div()
                            .w(px(36.))
                            .h(px(36.))
                            .mt(px(1.))
                            .flex_shrink_0()
                            .rounded_md()
                            .bg(t.tint(cat_color, 0.14))
                            .border_1()
                            .border_color(t.tint(cat_color, 0.26))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(render_app_icon(&resolved, 24.0, 19.0, t)),
                    )
                    // Text column
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            // Line 1: Title + class + status/mode pills + Edit button
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_ellipsis()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(t.fg_bright)
                                            .child(headline),
                                    )
                                    .when(!w.title.is_empty(), |d| {
                                        d.child(
                                            div()
                                                .max_w(px(170.))
                                                .flex_shrink_0()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .text_xs()
                                                .text_color(t.fg_dim)
                                                .child(elide_chars(&w.class, 22)),
                                        )
                                    })
                                    .when(w.floating, |d| d.child(tinted_pill("float", t.accent, t)))
                                    .when(w.pinned, |d| d.child(tinted_pill("pin", t.yellow, t)))
                                    .when(w.fullscreen > 0, |d| {
                                        d.child(tinted_pill(fs_label, t.yellow, t))
                                    })
                                    .when_some(w.group, |d, gid| {
                                        d.child(icon_pill("󰓩", format!("group {gid}"), t.accent, t))
                                    })
                                    .when_some(
                                        w.launch
                                            .terminal
                                            .as_ref()
                                            .and_then(|th| th.multiplexer.clone()),
                                        |d, mux| {
                                            d.child(icon_pill("󰆍", mux, t.green, t))
                                        },
                                    )
                                    .when_some(
                                        w.launch
                                            .herdr
                                            .as_ref()
                                            .filter(|h| !h.panes.is_empty()),
                                        |d, h| {
                                            let active =
                                                h.panes.iter().filter(|p| !p.disabled).count();
                                            let lbl = if active == 1 {
                                                "1 session".to_string()
                                            } else {
                                                format!("{active} sessions")
                                            };
                                            d.child(icon_pill("󰆍", lbl, t.green, t))
                                        },
                                    )
                                    .when_some(live_client, |d, c| {
                                        d.child(tinted_pill(
                                            format!("● Open · ws {}", c.workspace.name),
                                            t.green,
                                            t,
                                        ))
                                    })
                                    .when(live_client.is_none() && how.method.launched(), |d| {
                                        d.child(tinted_pill("○ Missing", t.accent, t))
                                    })
                                    .when(editable, |d| {
                                        d.child(small_button(
                                            ElementId::NamedInteger("inspect".into(), i as u64),
                                            if inspecting { "Edit ▴" } else { "Edit ▾" },
                                            t,
                                            cx.listener(move |this, _, _, cx| {
                                                this.toggle_inspect(i, cx)
                                            }),
                                        ))
                                    }),
                            )
                            // Line 2: Method summary + quick command disclosure + terminal quick-allow
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_ellipsis()
                                            .text_xs()
                                            .text_color(if how.method.launched() {
                                                t.fg_dim
                                            } else {
                                                t.yellow
                                            })
                                            .child(how.text),
                                    )
                                    .when_some(fg_to_allow, |d, prog| {
                                        let lbl: SharedString =
                                            format!("+ Always relaunch `{prog}`").into();
                                        d.child(
                                            div()
                                                .id(ElementId::NamedInteger(
                                                    "allow-fg".into(),
                                                    i as u64,
                                                ))
                                                .flex_shrink_0()
                                                .text_xs()
                                                .px_2()
                                                .py(px(1.))
                                                .rounded_sm()
                                                .bg(t.tint(t.accent, 0.14))
                                                .text_color(t.accent)
                                                .cursor_pointer()
                                                .hover(move |s| s.bg(t.accent).text_color(t.bg))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.always_relaunch_program(prog.clone(), cx)
                                                }))
                                                .child(lbl),
                                        )
                                    })
                                    .when(!editing_cmd, |d| {
                                        d.child(
                                            div()
                                                .id(ElementId::NamedInteger(
                                                    "cmd-toggle".into(),
                                                    i as u64,
                                                ))
                                                .flex_shrink_0()
                                                .text_xs()
                                                .text_color(t.fg_dim)
                                                .cursor_pointer()
                                                .hover(move |s| s.text_color(t.fg_bright))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.toggle_expanded(i, cx)
                                                }))
                                                .child(if expanded {
                                                    "▾ Command"
                                                } else {
                                                    "▸ Command"
                                                }),
                                        )
                                    }),
                            ),
                    ),
            )
            // Captured local Herdr pane sessions
            .when_some(
                w.launch.herdr.as_ref().filter(|h| !h.panes.is_empty()),
                |d, h| {
                    d.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .bg(t.bg_dark)
                            .border_1()
                            .border_color(t.hairline())
                            .flex()
                            .flex_col()
                            .gap_1()
                            .children(h.panes.iter().enumerate().map(|(pi, pane)| {
                                let where_text = pane
                                    .where_label
                                    .as_deref()
                                    .filter(|s| !s.is_empty())
                                    .map(|w| format!("{} · {w}", pane.address))
                                    .unwrap_or_else(|| pane.address.clone());
                                let pane_disabled = pane.disabled;
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .when(pane_disabled, |r| r.opacity(0.45))
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_xs()
                                            .text_color(t.fg_dim)
                                            .child(where_text),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_ellipsis()
                                            .font_family("monospace")
                                            .text_xs()
                                            .text_color(t.green)
                                            .child(pane.resume_command.clone()),
                                    )
                                    .when(editable, |r| {
                                        r.child(small_button(
                                            ElementId::NamedInteger(
                                                "herdr-pane-toggle".into(),
                                                ((i as u64) << 16) | (pi as u64),
                                            ),
                                            if pane_disabled { "Resume" } else { "Skip" },
                                            t,
                                            cx.listener(move |this, _, _, cx| {
                                                if let Some(d) = this.draft_mut() {
                                                    if d.toggle_herdr_pane(i, pi) {
                                                        cx.notify();
                                                    }
                                                }
                                            }),
                                        ))
                                    })
                            })),
                    )
                },
            )
            // Expanded monospace command preview strip
            .when(expanded && !editing_cmd, |d| {
                d.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .bg(t.bg_dark)
                        .border_1()
                        .border_color(t.hairline())
                        .font_family("monospace")
                        .text_xs()
                        .text_color(t.fg)
                        .child(command),
                )
            })
            // Collapsible Edit Inspector Drawer (progressive disclosure)
            .when(inspecting, |d| {
                d.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .p_2()
                        .rounded_sm()
                        .bg(t.bg_dark)
                        .border_1()
                        .border_color(t.hairline())
                        .flex()
                        .flex_col()
                        .gap_2()
                        // Row A: Placement controls
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(t.fg_dim)
                                        .pr_1()
                                        .child("Placement:"),
                                )
                                .when(w.workspace_id > 0, |d| {
                                    d.child(small_button(
                                        ElementId::NamedInteger("ws-prev".into(), i as u64),
                                        "ws −",
                                        t,
                                        cx.listener(move |this, _, _, cx| {
                                            this.shift_window_workspace(i, -1, cx)
                                        }),
                                    ))
                                    .child(small_button(
                                        ElementId::NamedInteger("ws-next".into(), i as u64),
                                        "ws +",
                                        t,
                                        cx.listener(move |this, _, _, cx| {
                                            this.shift_window_workspace(i, 1, cx)
                                        }),
                                    ))
                                })
                                .child(pill_toggle(
                                    ElementId::NamedInteger("float".into(), i as u64),
                                    "float",
                                    w.floating,
                                    t,
                                    cx.listener(move |this, _, _, cx| {
                                        this.toggle_window_floating(i, cx)
                                    }),
                                ))
                                .child(pill_toggle(
                                    ElementId::NamedInteger("pin".into(), i as u64),
                                    "pin",
                                    w.pinned,
                                    t,
                                    cx.listener(move |this, _, _, cx| {
                                        this.toggle_window_pinned(i, cx)
                                    }),
                                ))
                                .child(pill_toggle(
                                    ElementId::NamedInteger("fs".into(), i as u64),
                                    fs_label,
                                    w.fullscreen > 0,
                                    t,
                                    cx.listener(move |this, _, _, cx| {
                                        this.cycle_window_fullscreen(i, cx)
                                    }),
                                )),
                        )
                        // Row B: Launch controls
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(t.fg_dim)
                                        .pr_1()
                                        .child("Launch:"),
                                )
                                .when(has_terminal_fg, |d| {
                                    d.child(pill_toggle(
                                        ElementId::NamedInteger("relaunch-fg".into(), i as u64),
                                        "relaunch fg",
                                        term_relaunch_on,
                                        t,
                                        cx.listener(move |this, _, _, cx| {
                                            this.toggle_window_relaunch_fg(i, cx)
                                        }),
                                    ))
                                })
                                .when(has_desktop, |d| {
                                    d.child(pill_toggle(
                                        ElementId::NamedInteger("use-desktop".into(), i as u64),
                                        ".desktop",
                                        desktop_relaunch_on,
                                        t,
                                        cx.listener(move |this, _, _, cx| {
                                            this.toggle_window_desktop_relaunch(i, cx)
                                        }),
                                    ))
                                })
                                .child(small_button(
                                    ElementId::NamedInteger("toggle".into(), i as u64),
                                    if w.disabled { "Enable" } else { "Disable" },
                                    t,
                                    cx.listener(move |this, _, _, cx| this.toggle_disabled(i, cx)),
                                ))
                                .when(!editing_cmd, |d| {
                                    d.child(small_button(
                                        ElementId::NamedInteger("edit".into(), i as u64),
                                        "Edit command",
                                        t,
                                        cx.listener(move |this, _, window, cx| {
                                            this.start_edit_command(i, window, cx)
                                        }),
                                    ))
                                })
                                .child(div().flex_1())
                                .child(
                                    div()
                                        .id(ElementId::NamedInteger("remove-win".into(), i as u64))
                                        .flex_shrink_0()
                                        .text_xs()
                                        .px_2()
                                        .py(px(1.))
                                        .rounded_sm()
                                        .bg(t.tint(t.red, 0.12))
                                        .border_1()
                                        .border_color(t.tint(t.red, 0.35))
                                        .text_color(t.red)
                                        .cursor_pointer()
                                        .hover(move |s| s.bg(t.red).text_color(t.bg))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.remove_window(i, cx)
                                        }))
                                        .child("Remove"),
                                ),
                        )
                        // Inline command editor when active
                        .when(editing_cmd, |d| {
                            d.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(input_box(t, self.input.clone()))
                                    .child(small_button(
                                        "apply-command",
                                        "Apply",
                                        t,
                                        cx.listener(|this, _, window, cx| {
                                            this.submit_input(window, cx)
                                        }),
                                    ))
                                    .child(small_button(
                                        "clear-command",
                                        "No override",
                                        t,
                                        cx.listener(|this, _, window, cx| {
                                            this.clear_command(window, cx)
                                        }),
                                    ))
                                    .child(small_button(
                                        "cancel-command",
                                        "Cancel",
                                        t,
                                        cx.listener(|this, _, window, cx| {
                                            this.cancel_edit(window, cx)
                                        }),
                                    )),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(t.fg_dim)
                                    .child("Enter applies, Escape cancels. Empty or unchanged recorded command clears the override."),
                            )
                        }),
                )
            })
            .into_any_element()
    }

    fn footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let in_settings = self.view == ViewMode::Settings;
        let name = self.selected_name();
        let current = self.current();
        let has_selection = current.is_some();
        let dirty = name.as_deref().is_some_and(|n| self.dirty(n));
        let switch_icon: Option<&'static str> = if self.restoring {
            None
        } else if self.selected_name().as_deref() == Some(store::PREVIOUS) {
            Some("󰕌")
        } else {
            Some("󰯍")
        };
        let switch_disabled = self.restoring || dirty || !has_selection;

        let switch_pending = (!in_settings)
            .then_some(current)
            .flatten()
            .filter(|l| self.confirm_switch.as_deref() == Some(l.name.as_str()) && !self.restoring);

        div()
            .w_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .bg(t.bg)
            .border_t_1()
            .border_color(if switch_pending.is_some() {
                if self.confirm_switch_busy.is_empty() {
                    t.accent
                } else {
                    t.yellow
                }
            } else {
                t.hairline()
            })
            // Docked pre-switch confirmation strip right above the action bar
            // (never scrolled out of view).
            .when_some(switch_pending, |d, layout| {
                let preview =
                    restore::preview_switch(layout, &self.live_clients, &self.config);
                let has_busy = !self.confirm_switch_busy.is_empty();
                let card_tint = if has_busy { t.yellow } else { t.accent };
                let summarize = |items: &[String]| -> String {
                    if items.len() <= 4 {
                        items.join(", ")
                    } else {
                        format!(
                            "{}, +{} more",
                            items[..4].join(", "),
                            items.len() - 4
                        )
                    }
                };
                d.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .px_4()
                        .py_3()
                        .bg(t.tint(card_tint, 0.12))
                        .border_b_1()
                        .border_color(t.tint(card_tint, 0.50))
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(if has_busy { t.yellow } else { t.fg_bright })
                                        .child(if has_busy {
                                            format!(
                                                "⚠ {} active task(s) — Switch to `{}` anyway?",
                                                self.confirm_switch_busy.len(),
                                                layout.name
                                            )
                                        } else {
                                            format!("Confirm switch to `{}`", layout.name)
                                        }),
                                )
                                .child(tinted_pill(
                                    format!("Closes {}", preview.close.len()),
                                    if preview.close.is_empty() {
                                        t.fg_dim
                                    } else {
                                        t.red
                                    },
                                    t,
                                ))
                                .child(tinted_pill(
                                    format!("Keeps {}", preview.keep.len()),
                                    t.green,
                                    t,
                                ))
                                .child(tinted_pill(
                                    format!("Launches {}", preview.launch.len()),
                                    t.accent,
                                    t,
                                ))
                                .when(has_busy, |b| {
                                    b.child(
                                        div()
                                            .id("cancel-switch")
                                            .flex_shrink_0()
                                            .px_3()
                                            .py_1()
                                            .rounded_md()
                                            .text_sm()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .cursor_pointer()
                                            .bg(t.tint(t.green, 0.20))
                                            .border_1()
                                            .border_color(t.tint(t.green, 0.72))
                                            .text_color(t.green)
                                            .hover(move |s| s.bg(t.green).text_color(t.bg))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.confirm_switch = None;
                                                this.confirm_switch_busy.clear();
                                                cx.notify();
                                            }))
                                            .child("✓ Cancel (keep work)"),
                                    )
                                    .child(
                                        div()
                                            .id("confirm-switch")
                                            .flex_shrink_0()
                                            .px_3()
                                            .py_1()
                                            .rounded_md()
                                            .text_sm()
                                            .font_weight(FontWeight::MEDIUM)
                                            .cursor_pointer()
                                            .bg(t.tint(t.red, 0.16))
                                            .border_1()
                                            .border_color(t.tint(t.red, 0.55))
                                            .text_color(t.red)
                                            .hover(move |s| s.bg(t.red).text_color(t.bg))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.confirm_switch_now(cx)
                                            }))
                                            .child("Switch Anyway"),
                                    )
                                })
                                .when(!has_busy, |b| {
                                    b.child(button(
                                        "cancel-switch",
                                        "Cancel",
                                        t,
                                        false,
                                        false,
                                        cx.listener(|this, _, _, cx| {
                                            this.confirm_switch = None;
                                            this.confirm_switch_busy.clear();
                                            cx.notify();
                                        }),
                                    ))
                                    .child(button(
                                        "confirm-switch",
                                        "Confirm Switch",
                                        t,
                                        true,
                                        false,
                                        cx.listener(|this, _, _, cx| {
                                            this.confirm_switch_now(cx)
                                        }),
                                    ))
                                }),
                        )
                        .when(has_busy, |d| {
                            let extra = self.confirm_switch_busy.len().saturating_sub(4);
                            d.child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.))
                                    .children(self.confirm_switch_busy.iter().take(4).map(|b| {
                                        div()
                                            .w_full()
                                            .px(px(10.))
                                            .py(px(5.))
                                            .rounded_md()
                                            .bg(t.bg_light)
                                            .border_1()
                                            .border_color(t.tint(t.yellow, 0.35))
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .w(px(6.))
                                                    .h(px(6.))
                                                    .flex_shrink_0()
                                                    .rounded_full()
                                                    .bg(t.yellow),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(t.fg_bright)
                                                    .child(format!(
                                                        "{} · {}",
                                                        b.program, b.source
                                                    )),
                                            )
                                            .when(!b.detail.is_empty(), |r| {
                                                r.child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .truncate()
                                                        .text_ellipsis()
                                                        .text_xs()
                                                        .text_color(t.fg_dim)
                                                        .child(b.detail.clone()),
                                                )
                                            })
                                    }))
                                    .when(extra > 0, |c| {
                                        c.child(
                                            div()
                                                .text_xs()
                                                .text_color(t.yellow)
                                                .child(format!("+{extra} more active task(s)")),
                                        )
                                    }),
                            )
                        })
                        .when(!preview.close.is_empty(), |d| {
                            d.child(
                                div()
                                    .text_xs()
                                    .text_color(t.red)
                                    .child(format!(
                                        "Will close: {}",
                                        summarize(&preview.close)
                                    )),
                            )
                        })
                        .when(!preview.launch.is_empty(), |d| {
                            d.child(
                                div()
                                    .text_xs()
                                    .text_color(t.fg)
                                    .child(format!(
                                        "Will launch: {}",
                                        summarize(&preview.launch)
                                    )),
                            )
                        })
                        .child(
                            div()
                                .text_xs()
                                .text_color(t.fg_dim)
                                .child("Your current session is saved to `previous` first for 1-click rollback."),
                        ),
                )
            })
            .when(in_settings, |d| {
                d.child(
                    div()
                        .w_full()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .px(px(metrics::PAGE_PADDING))
                        .py(px(10.))
                        .child(button(
                            "back-to-layouts",
                            "← Back to Layouts",
                            t,
                            false,
                            false,
                            cx.listener(|this, _, window, cx| {
                                this.on_toggle_settings(&ToggleSettings, window, cx)
                            }),
                        ))
                        .child(button(
                            "refresh-settings",
                            "Refresh",
                            t,
                            false,
                            false,
                            cx.listener(|this, _, _, cx| this.reload(cx)),
                        ))
                        .child(div().flex_1())
                        .when(self.config_dirty, |d| {
                            d.child(tinted_pill("Unsaved settings", t.yellow, t))
                        }),
                )
            })
            // Expandable Restore options bar (toggled from `Restore options ▾`)
            .when(!in_settings && self.restore_options_open, |d| {
                d.child(
                    div()
                        .w_full()
                        .px(px(metrics::PAGE_PADDING))
                        .py(px(8.))
                        .bg(t.bg_light)
                        .border_b_1()
                        .border_color(t.hairline())
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(t.fg_dim)
                                .child("Restore options:"),
                        )
                        .child(pill_toggle(
                            "opt-all",
                            if self.restore_all {
                                "Launch all"
                            } else {
                                "Missing only"
                            },
                            self.restore_all,
                            t,
                            cx.listener(|this, _, _, cx| {
                                this.restore_all = !this.restore_all;
                                cx.notify();
                            }),
                        ))
                        .child(pill_toggle(
                            "opt-arrange",
                            if self.restore_arrange {
                                "Tile windows: On"
                            } else {
                                "Tile windows: Off"
                            },
                            self.restore_arrange,
                            t,
                            cx.listener(|this, _, _, cx| {
                                this.restore_arrange = !this.restore_arrange;
                                cx.notify();
                            }),
                        ))
                        .child(div().flex_1())
                        .child(small_button(
                            "opt-refresh",
                            "Refresh live state",
                            t,
                            cx.listener(|this, _, _, cx| this.reload(cx)),
                        )),
                )
            })
            // Clean bottom status & actions bar (matching reference screen 1:1)
            .when(!in_settings, |d| {
                let show_transient = !self.status_ok
                    || (!self.status.is_empty()
                        && !self.status.starts_with(&format!("{} layout(s)", self.layouts.len())));
                d.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .px(px(metrics::PAGE_PADDING))
                        .py(px(10.))
                        .flex()
                        .items_center()
                        .gap_3()
                        // Left: watcher status + auto-restore note (or transient feedback)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .w(px(7.))
                                        .h(px(7.))
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .bg(if self.watcher_running { t.green } else { t.red }),
                                )
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(t.fg_bright)
                                        .child(if self.watcher_running {
                                            "Watching"
                                        } else {
                                            "Watcher off"
                                        }),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_ellipsis()
                                        .text_xs()
                                        .text_color(if !self.status_ok {
                                            t.red
                                        } else {
                                            t.fg_dim
                                        })
                                        .child(if show_transient {
                                            self.status.clone()
                                        } else if self.watcher_running {
                                            "Auto-restores on login".into()
                                        } else {
                                            "Autosave paused".into()
                                        }),
                                )
                                .when(!self.watcher_running, |w| {
                                    w.child(small_button(
                                        "footer-restart-watcher",
                                        "Restart",
                                        t,
                                        cx.listener(|this, _, _, cx| {
                                            this.restart_watcher_service(cx)
                                        }),
                                    ))
                                }),
                        )
                        // Right: Restore options ▾  |  ⇄ Preview switch
                        .child(
                            div()
                                .id("toggle-restore-options")
                                .flex_shrink_0()
                                .px(px(8.))
                                .py(px(4.))
                                .rounded(px(6.))
                                .cursor_pointer()
                                .text_xs()
                                .bg(if self.restore_options_open {
                                    t.tint(t.fg, 0.10)
                                } else {
                                    t.tint(t.bg_dark, 0.0)
                                })
                                .text_color(if self.restore_all || !self.restore_arrange {
                                    t.accent
                                } else {
                                    t.fg
                                })
                                .hover(move |s| s.bg(t.tint(t.fg, 0.08)).text_color(t.fg_bright))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.restore_options_open = !this.restore_options_open;
                                    this.header_menu_open = false;
                                    cx.notify();
                                }))
                                .child(if self.restore_options_open {
                                    "Restore options  ▴"
                                } else {
                                    "Restore options  ▾"
                                }),
                        )
                        .child(div().w(px(1.)).h(px(14.)).bg(t.hairline()))
                        .child(
                            div()
                                .id("switch")
                                .flex_shrink_0()
                                .px(px(8.))
                                .py(px(4.))
                                .rounded(px(6.))
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .text_xs()
                                .text_color(t.fg)
                                .when(switch_disabled, |d| d.opacity(0.40))
                                .when(!switch_disabled, |d| {
                                    d.cursor_pointer()
                                        .hover(move |s| {
                                            s.bg(t.tint(t.fg, 0.08)).text_color(t.fg_bright)
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.restore_options_open = false;
                                            this.header_menu_open = false;
                                            this.request_switch_preview(cx)
                                        }))
                                })
                                .when_some(switch_icon, |d, ic| d.child(ic))
                                .child(if self.selected_name().as_deref() == Some(store::PREVIOUS) {
                                    "Switch back"
                                } else {
                                    "Preview switch"
                                }),
                        ),
                )
            })
    }
}

fn render_app_icon(
    resolved: &icons::ResolvedApp,
    img_px: f32,
    glyph_px: f32,
    t: Theme,
) -> AnyElement {
    if let Some(path) = &resolved.icon_path {
        img(path.clone())
            .w(px(img_px))
            .h(px(img_px))
            .object_fit(ObjectFit::Contain)
            .into_any_element()
    } else {
        div()
            .text_size(px(glyph_px))
            .line_height(px(glyph_px + 2.0))
            .text_color(resolved.visual.color(t))
            .child(resolved.visual.icon)
            .into_any_element()
    }
}

/// Pure vector 3-tile dwindle workspace mark (matching Encore's brand mark
/// and dynamically tinted to the active Omarchy theme).
fn encore_logo(size: f32, t: Theme) -> impl IntoElement {
    let gap = (size * 0.11).max(2.0);
    let left_w = (size * 0.52).round();
    let right_w = (size - left_w - gap).max(2.0);
    let top_h = (size * 0.54).round();
    let bot_h = (size - top_h - gap).max(2.0);
    let rad = (size * 0.16).max(2.0);
    div()
        .flex_shrink_0()
        .w(px(size))
        .h(px(size))
        .flex()
        .gap(px(gap))
        .child(div().w(px(left_w)).h(px(size)).rounded(px(rad)).bg(t.accent))
        .child(
            div()
                .w(px(right_w))
                .h(px(size))
                .flex()
                .flex_col()
                .gap(px(gap))
                .child(div().w_full().h(px(top_h)).rounded(px(rad)).bg(t.cyan))
                .child(div().w_full().h(px(bot_h)).rounded(px(rad)).bg(t.green)),
        )
}

fn tinted_pill(label: impl Into<SharedString>, color: Rgba, t: Theme) -> impl IntoElement {
    div()
        .flex_shrink_0()
        .text_xs()
        .px(px(8.))
        .py(px(1.))
        .rounded_full()
        .bg(t.tint(color, 0.16))
        .border_1()
        .border_color(t.tint(color, 0.42))
        .text_color(color)
        .child(label.into())
}

fn icon_pill(
    icon: &'static str,
    label: impl Into<SharedString>,
    color: Rgba,
    t: Theme,
) -> impl IntoElement {
    div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(6.))
        .text_xs()
        .px(px(8.))
        .py(px(1.))
        .rounded_full()
        .bg(t.tint(color, 0.16))
        .border_1()
        .border_color(t.tint(color, 0.42))
        .text_color(color)
        .child(div().flex_shrink_0().child(icon))
        .child(label.into())
}

fn icon_button_str(
    id: impl Into<ElementId>,
    icon: Option<&'static str>,
    label: SharedString,
    t: Theme,
    primary: bool,
    busy: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(6.))
        .px_3()
        .py_1()
        .rounded_md()
        .font_weight(if primary {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        })
        .bg(if primary {
            t.accent
        } else {
            t.tint(t.fg, 0.10)
        })
        .text_color(if primary { t.bg } else { t.fg_bright })
        .when(busy, |d| d.opacity(0.45).cursor_default())
        .when(!busy, |d| {
            d.cursor_pointer()
                .hover(|s| s.opacity(0.85))
                .on_click(on_click)
        })
        .when_some(icon, |d, ic| d.child(div().flex_shrink_0().child(ic)))
        .child(label)
}

fn button_str(
    id: impl Into<ElementId>,
    label: SharedString,
    t: Theme,
    primary: bool,
    busy: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    icon_button_str(id, None, label, t, primary, busy, on_click)
}

fn button(
    id: impl Into<ElementId>,
    label: &'static str,
    t: Theme,
    primary: bool,
    busy: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    button_str(id, label.into(), t, primary, busy, on_click)
}

fn pill_toggle(
    id: impl Into<ElementId>,
    label: &'static str,
    active: bool,
    t: Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .flex_shrink_0()
        .text_xs()
        .px_2()
        .py(px(2.))
        .rounded_sm()
        .border_1()
        .border_color(if active {
            t.tint(t.accent, 0.50)
        } else {
            t.hairline()
        })
        .bg(if active {
            t.tint(t.accent, 0.16)
        } else {
            t.bg_dark
        })
        .text_color(if active { t.fg_bright } else { t.fg_dim })
        .cursor_pointer()
        .hover(move |s| s.border_color(t.accent))
        .on_click(on_click)
        .child(label)
}

fn input_box(t: Theme, input: Entity<TextInput>) -> impl IntoElement {
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .px_2()
        .py_1()
        .rounded_sm()
        .bg(t.bg_dark)
        .border_1()
        .border_color(t.accent)
        .font_family("monospace")
        .text_xs()
        .child(input)
}

fn small_button(
    id: impl Into<ElementId>,
    label: &'static str,
    t: Theme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .flex_shrink_0()
        .text_xs()
        .px_2()
        .py(px(1.))
        .rounded_sm()
        .bg(t.tint(t.fg, 0.06))
        .border_1()
        .border_color(t.hairline())
        .text_color(t.fg)
        .cursor_pointer()
        .hover(move |s| s.bg(t.tint(t.fg, 0.14)).text_color(t.fg_bright))
        .on_click(on_click)
        .child(label)
}

impl Render for Manager {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        let viewport_w: f32 = window.viewport_size().width.into();
        div()
            .key_context(MANAGER_CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::on_select_prev))
            .on_action(cx.listener(Self::on_select_next))
            .on_action(cx.listener(Self::on_refresh))
            .on_action(cx.listener(Self::on_save_action))
            .on_action(cx.listener(Self::on_rename_action))
            .on_action(cx.listener(Self::on_delete_action))
            .on_action(cx.listener(Self::on_toggle_settings))
            .on_action(cx.listener(Self::on_focus_filter))
            .on_action(cx.listener(Self::on_escape_action))
            .on_action(cx.listener(Self::on_restore_action))
            .flex()
            .size_full()
            .bg(t.bg)
            .text_color(t.fg)
            .text_sm()
            .child(self.sidebar(cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(self.detail(viewport_w, cx))
                    .child(self.footer(cx)),
            )
    }
}

pub(crate) fn shorten_home(s: &str) -> String {
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return s.replace(&home, "~");
        }
    }
    s.to_string()
}

fn parse_initial_settings() -> Option<SettingsTab> {
    for arg in std::env::args().skip(1) {
        if arg == "--settings" {
            return Some(SettingsTab::Health);
        }
        if let Some(tab) = arg.strip_prefix("--settings=") {
            return Some(match tab.to_ascii_lowercase().as_str() {
                "behavior" => SettingsTab::Behavior,
                "apps" | "safety" => SettingsTab::Apps,
                "advanced" => SettingsTab::Advanced,
                _ => SettingsTab::Health,
            });
        }
    }
    None
}

fn main() {
    let initial_settings = parse_initial_settings();
    Application::new().run(move |cx: &mut App| {
        text_input::bind_keys(cx);
        bind_manager_keys(cx);
        let bounds = Bounds::centered(None, size(px(1080.), px(720.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("Encore".into()),
                    ..Default::default()
                }),
                app_id: Some("encore-ui".into()),
                window_min_size: Some(size(px(680.), px(420.))),
                ..Default::default()
            },
            move |window, cx| {
                window.set_window_title("Encore");
                let manager = cx.new(|cx| {
                    let mut m = Manager::new(window, cx);
                    if let Some(tab) = initial_settings {
                        m.view = ViewMode::Settings;
                        m.settings_tab = tab;
                        if tab == SettingsTab::Health {
                            m.refresh_diagnostics(cx);
                        }
                    }
                    m
                });
                let focus = manager.read(cx).focus.clone();
                window.focus(&focus);
                let weak = manager.downgrade();
                window.on_window_should_close(cx, move |_, cx| {
                    weak.update(cx, |m, cx| m.may_close(cx)).unwrap_or(true)
                });
                manager
            },
        )
        .expect("open window");
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.activate(true);
    });
}

#[cfg(test)]
mod ws_label_tests {
    use super::*;

    #[test]
    fn special_workspaces_with_zero_id_do_not_show_as_ws_0() {
        assert_eq!(ws_short_label(0, "special:minimized"), "S:minimized");
        assert_eq!(
            ws_header_label(0, "special:minimized"),
            "SPECIAL · minimized"
        );
        assert_eq!(ws_short_label(-98, "special:magic"), "S:magic");
        assert_eq!(ws_header_label(-98, "special:magic"), "SPECIAL · magic");
        assert_eq!(ws_short_label(0, "scratch"), "scratch");
        assert_eq!(ws_header_label(0, "scratch"), "NAMED · scratch");
        assert_eq!(ws_short_label(3, "3"), "WS 3");
        assert_eq!(ws_header_label(3, "3"), "WORKSPACE 3");

        // Distinct Hyprland 0.57 special workspaces (both id == 0) sort
        // after numbered workspaces and stay distinct in BTreeMap.
        let mut a = WindowEntry::default();
        a.workspace_id = 0;
        a.workspace_name = "special:minimized".into();
        let mut b = WindowEntry::default();
        b.workspace_id = 0;
        b.workspace_name = "special:magic".into();
        let mut c = WindowEntry::default();
        c.workspace_id = 2;
        c.workspace_name = "2".into();
        assert!(WsKey::from_window(&c) < WsKey::from_window(&b));
        assert_ne!(WsKey::from_window(&a), WsKey::from_window(&b));
        assert_eq!(elide_chars("foot", 22), "foot");
        assert_eq!(
            elide_chars("chrome-web.whatsapp.com__-Default", 22),
            "chrome-web.whatsapp.co…"
        );
    }
}
