//! Encore layout manager: a GPUI window with a Mission-Control-style workspace
//! overview strip, clean 2-line app cards with collapsible Edit drawers, live
//! session comparison, visual `config.toml` Settings, and streaming restore.
//! Colors follow the active Omarchy theme.

mod describe;
mod edit;
mod icons;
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

fn special_ws_label(name: &str) -> String {
    let trimmed = name.trim();
    let stripped = trimmed.strip_prefix("special:").unwrap_or(trimmed).trim();
    if stripped.is_empty() {
        "special".to_string()
    } else {
        stripped.to_string()
    }
}

fn ws_short_label(id: i32, name: &str) -> String {
    if is_special_ws(id, name) {
        format!("S:{}", special_ws_label(name))
    } else if id <= 0 && !name.trim().is_empty() {
        name.trim().to_string()
    } else {
        format!("WS {id}")
    }
}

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
                    // On initial open, land on the active restored layout or the
                    // live auto-saved `last` layout so everyday users immediately
                    // see what is currently backed up for their next login.
                    let preferred = self
                        .active_restored
                        .as_deref()
                        .and_then(|n| self.layouts.iter().position(|l| l.name == n))
                        .or_else(|| self.layouts.iter().position(|l| l.name == store::AUTO))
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
    /// (Saved → Monitor Profiles → Autosave & Backups), filtered by `filter_query`.
    fn visible_layout_indices(&self) -> Vec<usize> {
        let query = self.filter_query.trim().to_ascii_lowercase();
        let matching: Vec<(usize, &Layout)> = self
            .layouts
            .iter()
            .enumerate()
            .filter(|(_, l)| Self::layout_matches_filter(l, &query))
            .collect();
        let mut out = Vec::with_capacity(matching.len());
        for &(i, l) in &matching {
            if !is_auto_kind(&l.name) && !store::is_profile_layout(&l.name) {
                out.push(i);
            }
        }
        for &(i, l) in &matching {
            if store::is_profile_layout(&l.name) {
                out.push(i);
            }
        }
        for &(i, l) in &matching {
            if is_auto_kind(&l.name) && !store::is_profile_layout(&l.name) {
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
        if query.is_empty() {
            Some(self.selected)
        } else if Self::layout_matches_filter(&self.layouts[self.selected], &query) {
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
        }
    }

    /// Direct child index inside the `#layout-list` scroll container for layout
    /// `target`, accounting for section header children.
    fn sidebar_child_index(&self, target: usize) -> Option<usize> {
        let query = self.filter_query.trim().to_ascii_lowercase();
        let matching: Vec<(usize, &Layout)> = self
            .layouts
            .iter()
            .enumerate()
            .filter(|(_, l)| Self::layout_matches_filter(l, &query))
            .collect();
        let mut child_idx = 0usize;
        let sections: [Vec<usize>; 3] = [
            matching
                .iter()
                .filter(|(_, l)| !is_auto_kind(&l.name) && !store::is_profile_layout(&l.name))
                .map(|(i, _)| *i)
                .collect(),
            matching
                .iter()
                .filter(|(_, l)| store::is_profile_layout(&l.name))
                .map(|(i, _)| *i)
                .collect(),
            matching
                .iter()
                .filter(|(_, l)| is_auto_kind(&l.name) && !store::is_profile_layout(&l.name))
                .map(|(i, _)| *i)
                .collect(),
        ];
        for sec in sections {
            if sec.is_empty() {
                continue;
            }
            child_idx += 1; // section header child
            for idx in sec {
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
        let saved = capture::snapshot(name).and_then(|mut l| {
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
                self.set_status(format!("saved `{name}`"), true);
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

    fn select_minimap_window(&mut self, ws: WsKey, i: usize, cx: &mut Context<Self>) {
        if let Some(name) = self.selected_name() {
            let key = (name, i);
            if self.highlighted.as_ref() == Some(&key) {
                self.highlighted = None;
            } else {
                self.selected_workspace = Some(ws);
                self.highlighted = Some(key.clone());
                self.expanded.insert(key);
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
        self.run_layout_op(false, cx);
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
        self.run_layout_op(true, cx);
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

    fn run_layout_op(&mut self, is_switch: bool, cx: &mut Context<Self>) {
        if self.restoring {
            return;
        }
        let Some(layout) = self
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
                    if is_switch { "switching" } else { "restoring" }
                ),
                false,
            );
            cx.notify();
            return;
        }
        let opts = restore::Options {
            stagger: Duration::from_millis(self.config.restore_stagger_ms),
            missing_only: is_switch || !self.restore_all,
            arrange: self.restore_arrange,
            force: is_switch,
            ..Default::default()
        };
        self.restoring = true;
        let start_msg = if is_switch {
            format!("Switching to `{}`…", layout.name)
        } else {
            format!("Starting restore of `{}`…", layout.name)
        };
        self.restore_progress = Some(start_msg.clone());
        self.set_status(start_msg, true);
        cx.notify();

        let (tx, rx) = mpsc::channel::<RestoreEvent>();
        let (done_tx, done_rx) = mpsc::channel::<anyhow::Result<restore::Report>>();
        let name = layout.name.clone();
        std::thread::spawn(move || {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if is_switch {
                    restore::switch_with_progress(&layout, &opts, true, |ev| {
                        let _ = tx.send(ev);
                    })
                } else {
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
                            this.set_status(report::summary(&name, &r), r.failed.is_empty());
                            this.last_restore = Some(LastRestore {
                                layout: name,
                                at,
                                result: Ok(report::sections(&r)),
                            });
                        }
                        Err(e) => {
                            let verb = if is_switch { "switch" } else { "restore" };
                            let text = format!("{verb} failed: {e:#}");
                            this.set_status(text.clone(), false);
                            this.last_restore = Some(LastRestore {
                                layout: name,
                                at,
                                result: Err(text),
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
        let auto_rows: Vec<(usize, &Layout)> = matching
            .iter()
            .copied()
            .filter(|(_, l)| is_auto_kind(&l.name) && !store::is_profile_layout(&l.name))
            .collect();

        let live_profile_key = encore::model::monitor_profile_key_from_names(
            self.live_monitors.iter().map(String::as_str),
        );
        let render_row = |(i, l): (usize, &Layout), cx: &mut Context<Self>| {
            let selected = self.view == ViewMode::Layouts && i == self.selected;
            let dirty = self.dirty(&l.name);
            let active = self.active_restored.as_deref() == Some(l.name.as_str());
            let skipped = l.name == "last-skipped";
            let is_previous = l.name == store::PREVIOUS;
            let profile_key = l.name.strip_prefix(store::PROFILE_PREFIX);
            let is_live_profile =
                profile_key.is_some() && profile_key == live_profile_key.as_deref();
            let row_icon: Option<&'static str> = if profile_key.is_some() {
                Some("󰍹")
            } else if is_previous {
                Some("󰕌")
            } else {
                None
            };
            let display_name = profile_key
                .map(|k| k.replace('_', " + "))
                .unwrap_or_else(|| l.name.clone());
            let when = l
                .saved_at
                .with_timezone(&chrono::Local)
                .format("%b %-d, %H:%M");
            let mon_count = l.monitors.len();
            let meta_line = if mon_count > 1 {
                format!("{mon_count}m · {}w · {when}", l.windows.len())
            } else {
                format!("{}w · {when}", l.windows.len())
            };
            let mut app_icons: Vec<&'static str> = Vec::new();
            for w in &l.windows {
                if !w.disabled {
                    let ic = icons::for_window(w).icon;
                    if !app_icons.contains(&ic) && app_icons.len() < 4 {
                        app_icons.push(ic);
                    }
                }
            }

            div()
                .id(ElementId::NamedInteger("layout".into(), i as u64))
                .mx_2()
                .my(px(1.))
                .px_3()
                .py_2()
                .rounded_md()
                .cursor_pointer()
                .when(selected, |d| {
                    d.bg(t.tint(t.accent, 0.16))
                        .border_1()
                        .border_color(t.tint(t.accent, 0.35))
                })
                .when(!selected, |d| {
                    d.border_1()
                        .border_color(t.tint(t.bg_dark, 0.0))
                        .hover(move |s| s.bg(t.tint(t.fg, 0.06)))
                })
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.select(i, window, cx)
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .when_some(row_icon, |d, ic| {
                            d.child(
                                div()
                                    .flex_shrink_0()
                                    .text_color(if selected { t.accent } else { t.fg_dim })
                                    .child(ic),
                            )
                        })
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_ellipsis()
                                .font_weight(if selected {
                                    FontWeight::SEMIBOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(if selected { t.fg_bright } else { t.fg })
                                .child(display_name),
                        )
                        .when(is_live_profile, |d| {
                            d.child(tinted_pill("live", t.green, t))
                        })
                        .when(active, |d| {
                            d.child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .text_color(t.green)
                                    .child("✓"),
                            )
                        })
                        .when(skipped, |d| {
                            d.child(tinted_pill("skipped", t.red, t))
                        })
                        .when(dirty, |d| {
                            d.child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .text_color(t.yellow)
                                    .child("●"),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .mt(px(2.))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_ellipsis()
                                .text_xs()
                                .text_color(t.fg_dim)
                                .child(meta_line),
                        )
                        .when(!app_icons.is_empty(), |d| {
                            d.child(
                                div()
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .text_xs()
                                    .text_color(t.fg_dim)
                                    .children(app_icons.into_iter().map(|ic| div().child(ic))),
                            )
                        }),
                )
        };

        let is_filtering = matches!(self.editing, Some(Editing::Filter));
        let settings_active = self.view == ViewMode::Settings;

        div()
            .w(px(260.))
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
                    .gap_2()
                    .px_4()
                    .py_3()
                    .border_b_1()
                    .border_color(t.hairline())
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_color(t.fg_bright)
                            .font_weight(FontWeight::BOLD)
                            .child(div().text_color(t.accent).child("󰕮"))
                            .child("Encore"),
                    )
                    .child(
                        div()
                            .id("open-agent")
                            .text_xs()
                            .px_2()
                            .py(px(3.))
                            .rounded_md()
                            .cursor_pointer()
                            .bg(t.tint(t.accent, 0.14))
                            .border_1()
                            .border_color(t.tint(t.accent, 0.35))
                            .text_color(t.accent)
                            .hover(move |s| s.bg(t.accent).text_color(t.bg))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.launch_agent_helper(None, cx)
                            }))
                            .child("✦"),
                    )
                    .child(
                        div()
                            .id("open-settings")
                            .text_xs()
                            .px_2()
                            .py(px(3.))
                            .rounded_md()
                            .cursor_pointer()
                            .bg(if settings_active {
                                t.accent
                            } else {
                                t.tint(t.fg, 0.08)
                            })
                            .text_color(if settings_active { t.bg } else { t.fg })
                            .hover(|s| s.opacity(0.85))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.on_toggle_settings(&ToggleSettings, window, cx)
                            }))
                            .child(if self.config_dirty {
                                "⚙ Settings ●"
                            } else {
                                "⚙ Settings"
                            }),
                    ),
            )
            // Watcher status + filter bar
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(t.hairline())
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .items_center()
                            .child(tinted_pill(
                                if self.watcher_running {
                                    "● Watching"
                                } else {
                                    "○ Watcher off"
                                },
                                if self.watcher_running { t.green } else { t.fg_dim },
                                t,
                            )),
                    )
                    .child(small_button(
                        "filter-btn",
                        if self.filter_query.is_empty() {
                            "Filter"
                        } else {
                            "Filter ●"
                        },
                        t,
                        cx.listener(|this, _, window, cx| this.start_filter(window, cx)),
                    )),
            )
            .when(is_filtering || !self.filter_query.is_empty(), |d| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .px_3()
                        .py_2()
                        .border_b_1()
                        .border_color(t.hairline())
                        .when(is_filtering, |d| {
                            d.child(input_box(t, self.input.clone()))
                        })
                        .when(!is_filtering, |d| {
                            d.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_ellipsis()
                                    .text_xs()
                                    .text_color(t.accent)
                                    .child(format!("Filter: {}", self.filter_query)),
                            )
                        })
                        .child(small_button(
                            "clear-filter",
                            "×",
                            t,
                            cx.listener(|this, _, window, cx| {
                                this.filter_query.clear();
                                this.close_editor(window, cx);
                            }),
                        )),
                )
            })
            .child(
                div()
                    .id("layout-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.sidebar_scroll)
                    .w_full()
                    .py_2()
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
                    .when(!saved_rows.is_empty(), |d| {
                        d.child(
                            div()
                                .px_4()
                                .pt_1()
                                .pb_1()
                                .text_xs()
                                .text_color(t.fg_dim)
                                .font_weight(FontWeight::BOLD)
                                .child("SAVED"),
                        )
                        .children(saved_rows.into_iter().map(|r| render_row(r, cx)))
                    })
                    .when(!profile_rows.is_empty(), |d| {
                        d.child(
                            div()
                                .px_4()
                                .pt_3()
                                .pb_1()
                                .text_xs()
                                .text_color(t.fg_dim)
                                .font_weight(FontWeight::BOLD)
                                .child("MONITOR PROFILES"),
                        )
                        .children(profile_rows.into_iter().map(|r| render_row(r, cx)))
                    })
                    .when(!auto_rows.is_empty(), |d| {
                        let has_prunable = auto_rows.iter().any(|(_, l)| {
                            l.name == "last-skipped"
                                || (1..=store::BACKUPS)
                                    .any(|n| l.name == store::backup_name(n))
                        });
                        d.child(
                            div()
                                .px_3()
                                .pt_3()
                                .pb_1()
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
                                        .text_color(t.fg_dim)
                                        .font_weight(FontWeight::BOLD)
                                        .child("AUTOSAVE"),
                                )
                                .when(has_prunable, |d| {
                                    d.child(small_button(
                                        "prune-backups",
                                        "Clear",
                                        t,
                                        cx.listener(|this, _, _, cx| {
                                            this.request_prune_backups(cx)
                                        }),
                                    ))
                                }),
                        )
                        .children(auto_rows.into_iter().map(|r| render_row(r, cx)))
                    }),
            )
            .child(self.sidebar_actions(cx))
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
            return bar
                .child(
                    div()
                        .text_xs()
                        .text_color(t.fg_dim)
                        .child("Save current session as"),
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
        let is_user_layout = edit::auto_layout(&name).is_none();
        bar.child(
            div()
                .flex()
                .flex_wrap()
                .gap_1()
                .child(small_button(
                    "rename",
                    "Rename",
                    t,
                    cx.listener(|this, _, window, cx| this.start_rename(window, cx)),
                ))
                .when(is_user_layout, |d| {
                    d.child(small_button(
                        "update-from-live",
                        "Update live",
                        t,
                        cx.listener(|this, _, _, cx| this.update_selected_from_live(cx)),
                    ))
                })
                .child(small_button(
                    "delete",
                    "Delete…",
                    t,
                    cx.listener(|this, _, window, cx| this.ask_delete(window, cx)),
                )),
        )
        .into_any_element()
    }

    /// Mission-Control-style proportional workspace preview card with
    /// category-tinted tiles and centered app icons.
    fn hero_workspace_card(
        &self,
        ws: &WsKey,
        monitor: Option<&MonitorInfo>,
        windows: &[(usize, &WindowEntry)],
        live_match: &[Option<usize>],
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
        let ws_short = ws_short_label(ws.id, &first.workspace_name);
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
        let box_w: f32 = 160.0;
        let box_h: f32 = (box_w * (mh / mw)).clamp(76.0, 106.0);
        // Inside `.border_1()` on the preview box, usable interior is (box - 2px).
        let inner_w = box_w - 2.0;
        let inner_h = box_h - 2.0;
        let pad: f32 = 2.0;
        let sx = (inner_w - 2.0 * pad) / mw;
        let sy = (inner_h - 2.0 * pad) / mh;

        // In Hyprland `scrolling` workspaces, windows live on a horizontal
        // strip wider than the monitor, so off-screen windows have `at[0] < mx`
        // or `at[0] >= mx + mw`. Clamping them into monitor bounds would stack
        // them on top of each other — instead, lay non-floating scrolling
        // windows out as a clean proportional horizontal column strip.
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
                let col_gap: f32 = 2.0;
                let avail_w =
                    (inner_w - 2.0 * pad - col_gap * (cols.len() as f32 - 1.0)).max(12.0);
                let total_weight: f32 = cols
                    .iter()
                    .map(|(_, w)| (w.size[0].max(100)) as f32)
                    .sum();
                let mut cur_x = pad;
                let col_h = (inner_h - 2.0 * pad).max(12.0);
                for (k, (idx, w)) in cols.iter().enumerate() {
                    let share = (w.size[0].max(100) as f32) / total_weight.max(1.0);
                    let cw = if k + 1 == cols.len() {
                        (inner_w - pad - cur_x).max(10.0)
                    } else {
                        (avail_w * share).max(10.0)
                    };
                    scroll_rects.insert(*idx, (cur_x, pad, cw, col_h));
                    cur_x += cw + col_gap;
                }
            }
        }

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
            // 160px preview + 2*6px padding + 2*1px border = box_w + 14.0
            .w(px(box_w + 14.0))
            .p(px(6.))
            .rounded_md()
            .bg(if is_filtered {
                t.tint(t.accent, 0.14)
            } else {
                t.bg_light
            })
            .border_1()
            .border_color(if is_filtered { t.accent } else { t.hairline() })
            .when(editable, |d| {
                let target_ws_name = drop_ws_name.clone();
                let target_mon_name = drop_mon_name.clone();
                d.drag_over::<DraggedTile>(move |style, _, _, _| {
                    style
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
            .flex()
            .flex_col()
            .gap(px(5.))
            .child(
                div()
                    .relative()
                    .w(px(box_w))
                    .h(px(box_h))
                    .rounded_sm()
                    .bg(t.bg_dark)
                    .border_1()
                    .border_color(t.hairline())
                    .overflow_hidden()
                    .children(windows.iter().map(|&(i, w)| {
                        let (rx, ry, rw, rh) =
                            if let Some(&rect) = scroll_rects.get(&i) {
                                rect
                            } else {
                                let rx = (pad + (w.at[0] as f32 - mx) * sx)
                                    .clamp(pad, inner_w - pad - 8.0);
                                let ry = (pad + (w.at[1] as f32 - my) * sy)
                                    .clamp(pad, inner_h - pad - 8.0);
                                let rw =
                                    ((w.size[0] as f32) * sx).clamp(8.0, inner_w - pad - rx);
                                let rh =
                                    ((w.size[1] as f32) * sy).clamp(8.0, inner_h - pad - ry);
                                (rx, ry, rw, rh)
                            };
                        let resolved = self.icon_catalog.resolve_window(w);
                        let cat_color = resolved.visual.color(t);
                        let is_open = live_match.get(i).copied().flatten().is_some();
                        let is_hl = self.highlighted.as_ref() == Some(&(layout_name.clone(), i));
                        let fill = if is_hl {
                            t.tint(t.yellow, 0.28)
                        } else {
                            t.tint(cat_color, if w.floating { 0.28 } else { 0.18 })
                        };
                        let border = if is_hl {
                            t.yellow
                        } else if w.disabled {
                            t.fg_dim
                        } else if w.floating {
                            t.accent
                        } else if is_open {
                            t.tint(t.green, 0.75)
                        } else {
                            t.tint(cat_color, 0.55)
                        };
                        let show_icon = rw >= 16.0 && rh >= 16.0;
                        let show_text = rw >= 58.0 && rh >= 44.0;
                        let (img_px, glyph_px) = if rw >= 96.0 && rh >= 58.0 {
                            (34.0, 28.0)
                        } else if rw >= 52.0 && rh >= 36.0 {
                            (26.0, 22.0)
                        } else if rw >= 26.0 && rh >= 24.0 {
                            (18.0, 16.0)
                        } else {
                            (13.0, 12.0)
                        };
                        let tile_label = resolved.short_label(w);
                        let drag_payload = DraggedTile {
                            layout: layout_name.clone(),
                            window_idx: i,
                            label: tile_label.clone(),
                            bg: t.bg_dark,
                            border: t.yellow,
                            fg: t.fg_bright,
                        };
                        div()
                            .id(ElementId::NamedInteger("minimap-tile".into(), i as u64))
                            .absolute()
                            .left(px(rx))
                            .top(px(ry))
                            .w(px(rw))
                            .h(px(rh))
                            .px(px(3.))
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .rounded(px(3.))
                            .bg(fill)
                            .border_1()
                            .border_color(border)
                            .when(w.disabled, |d| d.opacity(0.35))
                            .hover(move |s| s.border_color(t.fg_bright))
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
                                d.child(render_app_icon(&resolved, img_px, glyph_px, t))
                            })
                            .when(show_text, |d| {
                                d.child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .truncate()
                                        .text_ellipsis()
                                        .text_center()
                                        .text_size(px(9.5))
                                        .text_color(t.fg)
                                        .child(tile_label),
                                )
                            })
                    })),
            )
            // Clickable caption bar to filter to this workspace
            .child(
                div()
                    .id(cap_id)
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_1()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_workspace_filter(ws_for_cap.clone(), cx)
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_ellipsis()
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(if is_filtered { t.accent } else { t.fg_bright })
                            .child(ws_short),
                    )
                    .when(!layout_mode.is_empty(), |d| {
                        d.child(
                            div()
                                .text_size(px(10.))
                                .text_color(t.fg_dim)
                                .child(layout_mode.to_string()),
                        )
                    })
                    .child(
                        div()
                            .text_size(px(10.))
                            .px(px(4.))
                            .rounded_sm()
                            .bg(t.bg_dark)
                            .text_color(t.fg_dim)
                            .child(format!("{}", windows.len())),
                    ),
            )
            .into_any_element()
    }

    fn detail(&self, cx: &mut Context<Self>) -> AnyElement {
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
                .child(
                    div()
                        .text_lg()
                        .text_color(t.fg_bright)
                        .child("󰕮  No layouts yet"),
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
        let draft = self.current_draft();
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

        // All workspaces for the Hero overview strip (unfiltered by selected_workspace).
        let mut all_by_ws: BTreeMap<WsKey, Vec<(usize, &WindowEntry)>> = BTreeMap::new();
        for (i, w) in layout.windows.iter().enumerate() {
            all_by_ws
                .entry(WsKey::from_window(w))
                .or_default()
                .push((i, w));
        }

        // Filtered workspaces for the window cards below.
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

        // Order recorded monitors left-to-right (x, y, name) so the Hero
        // workspace strip matches the user's physical desk layout.
        let mut ordered_monitors: Vec<&MonitorInfo> = layout.monitors.iter().collect();
        ordered_monitors.sort_by(|a, b| (a.x, a.y, a.name.as_str()).cmp(&(b.x, b.y, b.name.as_str())));

        let mut monitor_order: Vec<String> = ordered_monitors.iter().map(|m| m.name.clone()).collect();
        for wins in all_by_ws.values() {
            let m = &wins[0].1.monitor;
            if !m.is_empty() && !monitor_order.iter().any(|n| n == m) {
                monitor_order.push(m.clone());
            }
        }
        if all_by_ws.values().any(|wins| wins[0].1.monitor.is_empty()) {
            monitor_order.push(String::new());
        }

        let monitor_palette = [t.accent, t.yellow, t.green, t.red];
        let monitor_color = |mon_name: &str| -> Rgba {
            let idx = monitor_order
                .iter()
                .position(|n| n == mon_name)
                .unwrap_or(0);
            monitor_palette[idx % monitor_palette.len()]
        };

        let open_count = live_match.iter().filter(|m| m.is_some()).count();
        let monitors = ordered_monitors
            .iter()
            .map(|m| format!("{} {}×{}", m.name, m.width, m.height))
            .collect::<Vec<_>>()
            .join("  +  ");
        let saved = layout
            .saved_at
            .with_timezone(&chrono::Local)
            .format("%b %-d, %Y · %H:%M");

        div()
            .id("detail")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .child(
                div()
                    .w_full()
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_4()
                    // Layout title & metadata header
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_1()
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
                                            .text_xl()
                                            .text_color(t.fg_bright)
                                            .font_weight(FontWeight::BOLD)
                                            .child(layout.name.clone()),
                                    )
                                    .when(
                                        self.active_restored.as_deref()
                                            == Some(layout.name.as_str()),
                                        |d| d.child(tinted_pill("✓ active", t.green, t)),
                                    )
                                    .child(tinted_pill(
                                        format!("{open_count}/{} open", layout.windows.len()),
                                        if open_count == layout.windows.len() {
                                            t.green
                                        } else {
                                            t.accent
                                        },
                                        t,
                                    )),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(t.fg_dim)
                                    .child(format!("Saved {saved} · {monitors}")),
                            ),
                    )
                    // Streaming restore progress banner
                    .when_some(self.restore_progress.as_ref(), |d, msg| {
                        d.child(
                            div()
                                .w_full()
                                .min_w_0()
                                .px_3()
                                .py_2()
                                .rounded_md()
                                .bg(t.tint(t.accent, 0.16))
                                .border_1()
                                .border_color(t.tint(t.accent, 0.5))
                                .text_xs()
                                .text_color(t.fg_bright)
                                .child(msg.clone()),
                        )
                    })
                    .when_some(self.last_restore.as_ref(), |d, lr| {
                        d.child(self.restore_panel(lr, cx))
                    })
                    // Auto-layout banner: calm reassurance on `last` when watching,
                    // amber notice on backups/profiles or when watcher is stopped.
                    .when_some(auto, |d, why| {
                        let is_live_auto = layout.name == store::AUTO && self.watcher_running;
                        let banner_col = if is_live_auto { t.green } else { t.yellow };
                        let banner_text = if is_live_auto {
                            "✓ Auto-saved continuously — restores automatically on your next login. Save a named copy anytime to edit or switch workspaces."
                        } else {
                            why
                        };
                        d.child(
                            div()
                                .w_full()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap_3()
                                .px_3()
                                .py_2()
                                .rounded_md()
                                .bg(t.tint(banner_col, 0.10))
                                .border_1()
                                .border_color(t.tint(banner_col, 0.45))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(t.fg)
                                        .child(banner_text),
                                )
                                .child(button(
                                    "keep-copy",
                                    "Save named copy",
                                    t,
                                    false,
                                    false,
                                    cx.listener(|this, _, _, cx| this.keep_copy(cx)),
                                )),
                        )
                    })
                    // Hero Workspace Overview Strip grouped by monitor (left-to-right)
                    .when(!all_by_ws.is_empty(), |d| {
                        let populated_monitors = monitor_order
                            .iter()
                            .filter(|mon_name| {
                                all_by_ws.values().any(|wins| wins[0].1.monitor == **mon_name)
                            })
                            .count();
                        let multi_mon = populated_monitors > 1;
                        d.child(
                            div()
                                .w_full()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .flex()
                                        .flex_wrap()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .text_xs()
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(t.fg_dim)
                                                .child(if multi_mon {
                                                    format!("MONITORS & WORKSPACES ({populated_monitors})")
                                                } else {
                                                    "WORKSPACES".into()
                                                }),
                                        )
                                        .when(self.selected_workspace.is_some(), |d| {
                                            d.child(small_button(
                                                "clear-ws-filter",
                                                "Show all",
                                                t,
                                                cx.listener(|this, _, _, cx| {
                                                    this.selected_workspace = None;
                                                    this.highlighted = None;
                                                    cx.notify();
                                                }),
                                            ))
                                        })
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(t.fg_dim)
                                                .child(if auto.is_none() {
                                                    "Click a workspace to filter · click a tile to inspect · drag tiles across workspaces"
                                                } else {
                                                    "Click a workspace to filter · click a tile to inspect"
                                                }),
                                        ),
                                )
                                .children(monitor_order.iter().map(|mon_name| {
                                    let mon_info = layout
                                        .monitors
                                        .iter()
                                        .find(|m| m.name == *mon_name);
                                    let mon_ws: Vec<(&WsKey, &Vec<(usize, &WindowEntry)>)> =
                                        all_by_ws
                                            .iter()
                                            .filter(|(_, wins)| wins[0].1.monitor == *mon_name)
                                            .collect();
                                    let mon_col = monitor_color(mon_name);
                                    let mon_pill = if mon_name.is_empty() {
                                        tinted_pill("Unassigned display", mon_col, t)
                                            .into_any_element()
                                    } else {
                                        icon_pill("󰍹", mon_name.clone(), mon_col, t)
                                            .into_any_element()
                                    };
                                    let res_label = mon_info.map(|m| {
                                        if (m.scale - 1.0).abs() > 0.01 {
                                            format!("{}×{} @ {:.2}x", m.width, m.height, m.scale)
                                                .replace("0x", "x")
                                                .replace(".x", "x")
                                        } else {
                                            format!("{}×{}", m.width, m.height)
                                        }
                                    });
                                    let win_total: usize =
                                        mon_ws.iter().map(|(_, wins)| wins.len()).sum();
                                    let conn_state = if mon_name.is_empty() || self.live_monitors.is_empty() {
                                        None
                                    } else if self.live_monitors.iter().any(|m| m == mon_name) {
                                        Some(true)
                                    } else {
                                        Some(false)
                                    };

                                    div()
                                        .w_full()
                                        .p_2()
                                        .rounded_lg()
                                        .bg(t.tint(mon_col, 0.05))
                                        .border_1()
                                        .border_color(t.tint(mon_col, 0.28))
                                        .flex()
                                        .flex_col()
                                        .gap_2()
                                        .child(
                                            div()
                                                .w_full()
                                                .flex()
                                                .items_center()
                                                .gap_2()
                                                .child(mon_pill)
                                                .when_some(res_label, |d, res| {
                                                    d.child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(t.fg_dim)
                                                            .child(res),
                                                    )
                                                })
                                                .when_some(conn_state, |d, connected| {
                                                    d.child(tinted_pill(
                                                        if connected {
                                                            "● connected"
                                                        } else {
                                                            "○ unplugged"
                                                        },
                                                        if connected { t.green } else { t.yellow },
                                                        t,
                                                    ))
                                                })
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .text_right()
                                                        .text_xs()
                                                        .text_color(t.fg_dim)
                                                        .child(format!(
                                                            "{} ws · {win_total}w",
                                                            mon_ws.len()
                                                        )),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .flex()
                                                .flex_wrap()
                                                .gap_2()
                                                .when(mon_ws.is_empty() && auto.is_some(), |d| {
                                                    d.child(
                                                        div()
                                                            .px_1()
                                                            .py_1()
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
                                                        cx,
                                                    )
                                                }))
                                                // "+ New WS" drop target on editable layouts so
                                                // users can drag any tile onto a fresh workspace
                                                // on this monitor.
                                                .when(auto.is_none(), |d| {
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
                                                        .or_else(|| {
                                                            mon_info.and_then(|m| {
                                                                m.active_workspace_id
                                                                    .filter(|id| *id > 0)
                                                            })
                                                        })
                                                        .unwrap_or(1);
                                                    let mut next_ws = base_ws;
                                                    while used_ws.contains(&next_ws) {
                                                        next_ws += 1;
                                                    }
                                                    let next_ws_name = next_ws.to_string();
                                                    let target_mon = (!mon_name.is_empty())
                                                        .then(|| mon_name.clone());
                                                    let drop_id = (next_ws as i64 + 50_000) as u64;
                                                    d.child(
                                                        div()
                                                            .id(ElementId::NamedInteger(
                                                                "hero-new-ws".into(),
                                                                drop_id,
                                                            ))
                                                            .flex_shrink_0()
                                                            .w(px(120.))
                                                            .min_h(px(110.))
                                                            .p(px(8.))
                                                            .rounded_md()
                                                            .bg(t.tint(mon_col, 0.04))
                                                            .border_1()
                                                            .border_color(t.tint(mon_col, 0.30))
                                                            .flex()
                                                            .flex_col()
                                                            .items_center()
                                                            .justify_center()
                                                            .gap_1()
                                                            .drag_over::<DraggedTile>(
                                                                move |style, _, _, _| {
                                                                    style
                                                                        .border_color(t.yellow)
                                                                        .bg(t.tint(t.yellow, 0.16))
                                                                },
                                                            )
                                                            .on_drop::<DraggedTile>(cx.listener(
                                                                move |this, drag, _, cx| {
                                                                    this.move_tile_to_workspace(
                                                                        drag,
                                                                        next_ws,
                                                                        &next_ws_name,
                                                                        target_mon.as_deref(),
                                                                        cx,
                                                                    );
                                                                },
                                                            ))
                                                            .child(
                                                                div()
                                                                    .text_base()
                                                                    .font_weight(FontWeight::BOLD)
                                                                    .text_color(mon_col)
                                                                    .child(format!("+ WS {next_ws}")),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_size(px(10.))
                                                                    .text_center()
                                                                    .text_color(t.fg_dim)
                                                                    .child("Drop tile here"),
                                                            ),
                                                    )
                                                }),
                                        )
                                })),
                        )
                    })
                    // Per-layout hooks (`on_enter` / `on_leave`)
                    .when(
                        auto.is_none()
                            || layout.on_enter.is_some()
                            || layout.on_leave.is_some(),
                        |d| {
                            let editable = auto.is_none();
                            let editing_enter = matches!(
                                &self.editing,
                                Some(Editing::HookEnter { layout: n }) if n == &layout.name
                            );
                            let editing_leave = matches!(
                                &self.editing,
                                Some(Editing::HookLeave { layout: n }) if n == &layout.name
                            );
                            let has_enter = layout.on_enter.is_some();
                            let has_leave = layout.on_leave.is_some();
                            d.child(
                                div()
                                    .w_full()
                                    .px_3()
                                    .py_2()
                                    .rounded_md()
                                    .bg(t.bg_light)
                                    .border_1()
                                    .border_color(t.hairline())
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
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(t.fg_dim)
                                                    .child("⚡ LAYOUT HOOKS"),
                                            )
                                            .when(!has_enter && !has_leave && !editing_enter && !editing_leave, |d| {
                                                d.child(
                                                    div()
                                                        .flex_1()
                                                        .text_xs()
                                                        .text_color(t.fg_dim)
                                                        .child("Optional commands run on restore or switch (e.g. theme, DND, dev service)"),
                                                )
                                            })
                                            .when(has_enter || has_leave || editing_enter || editing_leave, |d| {
                                                d.child(div().flex_1())
                                            })
                                            .when(editable && !editing_enter, |d| {
                                                d.child(small_button(
                                                    "edit-hook-enter",
                                                    if has_enter { "Edit on_enter" } else { "+ on_enter" },
                                                    t,
                                                    cx.listener(|this, _, window, cx| {
                                                        this.start_hook_edit(true, window, cx)
                                                    }),
                                                ))
                                            })
                                            .when(editable && !editing_leave, |d| {
                                                d.child(small_button(
                                                    "edit-hook-leave",
                                                    if has_leave { "Edit on_leave" } else { "+ on_leave" },
                                                    t,
                                                    cx.listener(|this, _, window, cx| {
                                                        this.start_hook_edit(false, window, cx)
                                                    }),
                                                ))
                                            }),
                                    )
                                    .when(editing_enter || editing_leave, |d| {
                                        let label = if editing_enter { "on_enter:" } else { "on_leave:" };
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
                                                        .child(label),
                                                )
                                                .child(input_box(t, self.input.clone()))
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
                                    .when_some(layout.on_enter.as_ref().filter(|_| !editing_enter), |d, cmd| {
                                        d.child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_2()
                                                .child(tinted_pill("on_enter", t.green, t))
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
                                                        cx.listener(|this, _, _, cx| {
                                                            this.clear_hook(true, cx)
                                                        }),
                                                    ))
                                                }),
                                        )
                                    })
                                    .when_some(layout.on_leave.as_ref().filter(|_| !editing_leave), |d, cmd| {
                                        d.child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_2()
                                                .child(tinted_pill("on_leave", t.yellow, t))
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
                                                        cx.listener(|this, _, _, cx| {
                                                            this.clear_hook(false, cx)
                                                        }),
                                                    ))
                                                }),
                                        )
                                    }),
                            )
                        },
                    )
                    // Per-workspace clean window cards
                    .children(by_workspace.into_iter().map(|(ws, windows)| {
                        let first = windows[0].1;
                        let ws_title = ws_header_label(ws.id, &first.workspace_name);
                        let layout_mode = windows
                            .iter()
                            .find_map(|(_, w)| w.tiled_layout.as_deref())
                            .unwrap_or("");
                        let mon_name = first.monitor.clone();
                        let mon_col = monitor_color(&mon_name);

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
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(t.accent)
                                            .child(ws_title),
                                    )
                                    .when(!layout_mode.is_empty(), |d| {
                                        d.child(tinted_pill(layout_mode.to_string(), t.fg_dim, t))
                                    })
                                    .when(!mon_name.is_empty(), |d| {
                                        d.child(icon_pill("󰍹", mon_name.clone(), mon_col, t))
                                    }),
                            )
                            .children(windows.into_iter().map(|(i, w)| {
                                let changed = draft.is_some_and(|d| d.window_changed(i));
                                let live_client = live_match
                                    .get(i)
                                    .copied()
                                    .flatten()
                                    .and_then(|idx| self.live_clients.get(idx));
                                self.window_row(i, w, auto.is_none(), changed, live_client, cx)
                            }))
                    }))
                    // Unlisted live windows section
                    .when(!unlisted_live.is_empty(), |d| {
                        let editable = auto.is_none();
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
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(t.fg_dim)
                                        .child(format!(
                                            "OPEN NOW, NOT IN THIS LAYOUT ({})",
                                            unlisted_live.len()
                                        )),
                                )
                                .children(unlisted_live.into_iter().map(|(cidx, c)| {
                                    let resolved = self.icon_catalog.resolve_class(&c.class);
                                    let cat_color = resolved.visual.color(t);
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .px_3()
                                        .py_2()
                                        .rounded_md()
                                        .bg(t.bg_dark)
                                        .border_1()
                                        .border_color(t.hairline())
                                        .child(
                                            div()
                                                .w(px(24.))
                                                .h(px(24.))
                                                .flex_shrink_0()
                                                .rounded_sm()
                                                .bg(t.tint(cat_color, 0.14))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .child(render_app_icon(&resolved, 16.0, 12.0, t)),
                                        )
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
                                        .child(tinted_pill(
                                            format!("ws {}", c.workspace.name),
                                            t.fg_dim,
                                            t,
                                        ))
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
                    }),
            )
            .into_any_element()
    }

    fn settings_view(&self, cx: &mut Context<Self>) -> AnyElement {
        self.render_settings(cx)
    }

    fn restore_panel(&self, lr: &LastRestore, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme;
        let tone = |tone: report::Tone| match tone {
            report::Tone::Good => t.green,
            report::Tone::Plain => t.fg,
            report::Tone::Warn => t.yellow,
            report::Tone::Bad => t.red,
        };
        let body = match &lr.result {
            Err(e) => div()
                .text_xs()
                .text_color(t.red)
                .child(e.clone())
                .into_any_element(),
            Ok(sections) if sections.is_empty() => div()
                .text_xs()
                .text_color(t.fg_dim)
                .child("Nothing to do.")
                .into_any_element(),
            Ok(sections) => div()
                .flex()
                .flex_col()
                .gap_2()
                .children(sections.iter().map(|s| {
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
                .into_any_element(),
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
            .bg(t.bg_dark)
            .border_1()
            .border_color(t.hairline())
            .child(
                div()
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
                            .child(format!("Last restore: `{}` at {}", lr.layout, lr.at)),
                    )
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
            .child(body)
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
        let changed = self.current_draft().map_or(0, Draft::changed_windows);

        let (launchable_total, missing_count) = match current {
            Some(layout) => {
                let launchable: Vec<&WindowEntry> = layout
                    .windows
                    .iter()
                    .filter(|w| restore::skip_reason(w).is_none())
                    .collect();
                let present = restore::match_present(&launchable, &self.live_clients);
                let missing = present.iter().filter(|m| m.is_none()).count();
                (launchable.len(), missing)
            }
            None => (0, 0),
        };
        let restore_label: SharedString = if self.restoring {
            "Restoring…".into()
        } else if !has_selection {
            "Restore".into()
        } else if self.restore_all {
            format!("Launch all {launchable_total}").into()
        } else if missing_count == 0 {
            "All windows open".into()
        } else {
            format!("Restore {missing_count} missing").into()
        };
        let restore_disabled =
            self.restoring || dirty || !has_selection || (!self.restore_all && missing_count == 0);
        let (switch_icon, switch_label): (Option<&'static str>, SharedString) = if self.restoring {
            (None, "Switching…".into())
        } else if self.selected_name().as_deref() == Some(store::PREVIOUS) {
            (Some("󰕌"), "Switch back".into())
        } else {
            (Some("󰯍"), "Switch".into())
        };
        let switch_disabled = self.restoring || dirty || !has_selection;

        let switch_pending = (!in_settings)
            .then_some(current)
            .flatten()
            .filter(|l| self.confirm_switch.as_deref() == Some(l.name.as_str()) && !self.restoring);

        div()
            .w_full()
            .flex()
            .flex_col()
            .bg(t.bg_dark)
            .border_t_1()
            .border_color(if switch_pending.is_some() {
                t.accent
            } else {
                t.hairline()
            })
            // Docked pre-switch confirmation strip right above the action bar
            // (never scrolled out of view).
            .when_some(switch_pending, |d, layout| {
                let preview =
                    restore::preview_switch(layout, &self.live_clients, &self.config);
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
                        .bg(t.tint(t.accent, 0.14))
                        .border_b_1()
                        .border_color(t.tint(t.accent, 0.45))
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
                                        .flex_1()
                                        .min_w_0()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(t.fg_bright)
                                        .child(format!(
                                            "Confirm switch to `{}`",
                                            layout.name
                                        )),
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
                                .child(button(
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
                                    if self.confirm_switch_busy.is_empty() {
                                        "Confirm Switch"
                                    } else {
                                        "Switch Anyway"
                                    },
                                    t,
                                    true,
                                    false,
                                    cx.listener(|this, _, _, cx| {
                                        this.confirm_switch_now(cx)
                                    }),
                                )),
                        )
                        .when(!self.confirm_switch_busy.is_empty(), |d| {
                            let summary = self
                                .confirm_switch_busy
                                .iter()
                                .take(3)
                                .map(|b| format!("{} ({})", b.program, b.source))
                                .collect::<Vec<_>>()
                                .join(", ");
                            let extra = self.confirm_switch_busy.len().saturating_sub(3);
                            let line = if extra > 0 {
                                format!(
                                    "Active work in closing windows: {summary}, +{extra} more"
                                )
                            } else {
                                format!("Active work in closing windows: {summary}")
                            };
                            d.child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(t.yellow)
                                    .child(line),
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
                        .px_4()
                        .py_2()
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
            .when(!in_settings, |d| {
                d.child(
                    div()
                        .w_full()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .px_4()
                        .py_2()
                        .child(button(
                            "refresh",
                            "Refresh",
                            t,
                            false,
                            false,
                            cx.listener(|this, _, _, cx| this.reload(cx)),
                        ))
                        .child(button(
                            "save",
                            "Save…",
                            t,
                            false,
                            false,
                            cx.listener(|this, _, window, cx| {
                                this.start_save_snapshot(window, cx)
                            }),
                        ))
                        .when(dirty, |d| {
                            d.child(div().w(px(4.)))
                                .child(tinted_pill(format!("{changed} edited"), t.yellow, t))
                                .child(button(
                                    "save-edits",
                                    "Save edits",
                                    t,
                                    true,
                                    false,
                                    cx.listener(|this, _, window, cx| {
                                        this.save_edits(window, cx)
                                    }),
                                ))
                                .child(button(
                                    "discard-edits",
                                    "Discard",
                                    t,
                                    false,
                                    false,
                                    cx.listener(|this, _, window, cx| {
                                        this.discard_edits(window, cx)
                                    }),
                                ))
                        })
                        .child(div().flex_1())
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
                                "Tile: On"
                            } else {
                                "Tile: Off"
                            },
                            self.restore_arrange,
                            t,
                            cx.listener(|this, _, _, cx| {
                                this.restore_arrange = !this.restore_arrange;
                                cx.notify();
                            }),
                        ))
                        .child(icon_button_str(
                            "switch",
                            switch_icon,
                            switch_label,
                            t,
                            false,
                            switch_disabled,
                            cx.listener(|this, _, _, cx| this.request_switch_preview(cx)),
                        ))
                        .child(button_str(
                            "restore",
                            restore_label,
                            t,
                            true,
                            restore_disabled,
                            cx.listener(|this, _, _, cx| this.restore_selected(cx)),
                        )),
                )
            })
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_3()
                    .px_4()
                    .py_1()
                    .border_t_1()
                    .border_color(t.hairline())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_ellipsis()
                            .text_xs()
                            .text_color(if self.status_ok { t.fg_dim } else { t.red })
                            .child(self.status.clone()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(keycap_hint("Ctrl+S", "save", t))
                            .child(keycap_hint("Ctrl+F", "filter", t))
                            .child(keycap_hint("F2", "rename", t))
                            .child(keycap_hint("Ctrl+,", "settings", t)),
                    ),
            )
    }
}

fn keycap(label: &'static str, t: Theme) -> impl IntoElement {
    div()
        .px(px(5.))
        .py(px(1.))
        .rounded(px(4.))
        .bg(t.bg_dark)
        .border_1()
        .border_color(t.tint(t.fg, 0.24))
        .font_family("monospace")
        .text_xs()
        .text_color(t.fg_bright)
        .child(label)
}

fn keycap_hint(key: &'static str, label: &'static str, t: Theme) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap(px(4.))
        .child(keycap(key, t))
        .child(div().text_xs().text_color(t.fg_dim).child(label))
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

fn tinted_pill(label: impl Into<SharedString>, color: Rgba, t: Theme) -> impl IntoElement {
    div()
        .flex_shrink_0()
        .text_xs()
        .px_2()
        .py(px(1.))
        .rounded_sm()
        .bg(t.tint(color, 0.16))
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
        .px_2()
        .py(px(1.))
        .rounded_sm()
        .bg(t.tint(color, 0.16))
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
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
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
            .flex_col()
            .size_full()
            .bg(t.bg)
            .text_color(t.fg)
            .text_sm()
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.sidebar(cx))
                    .child(self.detail(cx)),
            )
            .child(self.footer(cx))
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
