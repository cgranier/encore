//! Encore layout manager: a GPUI window with a Mission-Control-style workspace
//! overview strip, clean 2-line app cards with collapsible Edit drawers, live
//! session comparison, visual `config.toml` Settings, and streaming restore.
//! Colors follow the active Omarchy theme.

mod describe;
mod edit;
mod icons;
mod report;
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
    SharedString, Subscription, TitlebarOptions, Window, WindowBounds, WindowOptions,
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    Layouts,
    Settings,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConfigList {
    RelaunchForeground,
    IgnoreClasses,
    IgnoreTitles,
    TerminalClasses,
    CaptureEnv,
    NeverSignal,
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
    selected_workspace: Option<i32>,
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
    settings_advanced_open: bool,
    drafts: HashMap<String, Draft>,
    input: Entity<TextInput>,
    editing: Option<Editing>,
    confirm_delete: Option<String>,
    confirm_switch: Option<String>,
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
            settings_advanced_open: false,
            drafts: HashMap::new(),
            input,
            editing: None,
            confirm_delete: None,
            confirm_switch: None,
            close_warned: false,
            expanded: HashSet::new(),
            inspecting: HashSet::new(),
            highlighted: None,
            last_restore: None,
            focus: cx.focus_handle(),
            _input_events: sub,
        };
        m.load_layouts();
        m.refresh_live_state();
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
                    self.selected = self.selected.min(self.layouts.len().saturating_sub(1));
                }
                self.set_status(
                    format!(
                        "{} layout(s) in {}",
                        self.layouts.len(),
                        store::layouts_dir().display()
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

    fn selected_name(&self) -> Option<String> {
        self.layouts.get(self.selected).map(|l| l.name.clone())
    }

    fn current(&self) -> Option<&Layout> {
        let l = self.layouts.get(self.selected)?;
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
        let l = self.layouts.get(self.selected)?;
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
            self.selected_workspace = None;
            self.highlighted = None;
        }
        self.view = ViewMode::Layouts;
        self.selected = i;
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
        match capture::snapshot(name).and_then(|l| store::save(&l)) {
            Ok(_) => {
                self.drafts.remove(name);
                self.close_editor(window, cx);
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
        let prev_hooks = self
            .layouts
            .iter()
            .find(|l| l.name == name)
            .map(|l| (l.on_enter.clone(), l.on_leave.clone()));
        let saved = capture::snapshot(&name).and_then(|mut l| {
            if let Some((enter, leave)) = prev_hooks {
                l.on_enter = enter;
                l.on_leave = leave;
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

    fn toggle_workspace_filter(&mut self, ws: i32, cx: &mut Context<Self>) {
        if self.selected_workspace == Some(ws) {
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

    fn select_minimap_window(&mut self, ws: i32, i: usize, cx: &mut Context<Self>) {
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
        self.input
            .update(cx, |input, cx| input.set(text, placeholder, cx));
        window.focus(&self.input.focus_handle(cx));
        cx.notify();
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
        let Some(l) = self.layouts.get(self.selected) else {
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
        self.run_layout_op(false, cx);
    }

    fn request_switch_preview(&mut self, cx: &mut Context<Self>) {
        let Some(name) = self.selected_name() else {
            return;
        };
        if self.confirm_switch.as_deref() == Some(name.as_str()) {
            self.confirm_switch = None;
        } else {
            self.confirm_switch = Some(name);
        }
        cx.notify();
    }

    fn confirm_switch_now(&mut self, cx: &mut Context<Self>) {
        self.confirm_switch = None;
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

    fn prune_stale_backups(&mut self, cx: &mut Context<Self>) {
        let to_prune: Vec<String> = self
            .layouts
            .iter()
            .filter(|l| {
                l.name == "last-skipped"
                    || (1..=store::BACKUPS).any(|n| l.name == store::backup_name(n))
            })
            .map(|l| l.name.clone())
            .collect();
        if to_prune.is_empty() {
            self.set_status("no backup generations to prune", true);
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
        self.set_status(format!("pruned {removed} backup layout(s)"), true);
        cx.notify();
    }

    fn run_layout_op(&mut self, is_switch: bool, cx: &mut Context<Self>) {
        if self.restoring {
            return;
        }
        let Some(layout) = self.layouts.get(self.selected).cloned() else {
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
            missing_only: is_switch || !self.restore_all,
            arrange: self.restore_arrange,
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
        if !self.layouts.is_empty() && self.selected > 0 {
            self.select(self.selected - 1, window, cx);
        }
    }

    fn on_select_next(&mut self, _: &SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected + 1 < self.layouts.len() {
            self.select(self.selected + 1, window, cx);
        }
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
        } else if self.confirm_delete.is_some() {
            self.confirm_delete = None;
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
        let query = self.filter_query.to_ascii_lowercase();
        let is_auto_kind = |name: &str| edit::auto_layout(name).is_some() || name == "last-skipped";

        let matching: Vec<(usize, &Layout)> = self
            .layouts
            .iter()
            .enumerate()
            .filter(|(_, l)| {
                query.is_empty()
                    || l.name.to_ascii_lowercase().contains(&query)
                    || l.windows.iter().any(|w| {
                        w.class.to_ascii_lowercase().contains(&query)
                            || w.title.to_ascii_lowercase().contains(&query)
                    })
            })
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
            let display_name = profile_key
                .map(|k| format!("󰍹 {}", k.replace('_', " + ")))
                .unwrap_or_else(|| {
                    if is_previous {
                        "󰕌 previous".into()
                    } else {
                        l.name.clone()
                    }
                });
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
                    if !app_icons.contains(&ic) && app_icons.len() < 5 {
                        app_icons.push(ic);
                    }
                }
            }
            let icon_strip = app_icons.join(" ");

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
                        .gap_1()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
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
                                .text_xs()
                                .text_color(t.fg_dim)
                                .child(meta_line),
                        )
                        .when(!icon_strip.is_empty(), |d| {
                            d.child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .text_color(t.tint(t.fg, 0.65))
                                    .child(icon_strip),
                            )
                        }),
                )
        };

        let is_filtering = matches!(self.editing, Some(Editing::Filter));
        let settings_active = self.view == ViewMode::Settings;

        div()
            .w(px(244.))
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
                    .child(
                        div()
                            .w_full()
                            .py_2()
                            .flex()
                            .flex_col()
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
                                        .px_4()
                                        .pt_3()
                                        .pb_1()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .flex_1()
                                                .text_xs()
                                                .text_color(t.fg_dim)
                                                .font_weight(FontWeight::BOLD)
                                                .child("AUTOSAVE & BACKUPS"),
                                        )
                                        .when(has_prunable, |d| {
                                            d.child(small_button(
                                                "prune-backups",
                                                "Prune",
                                                t,
                                                cx.listener(|this, _, _, cx| {
                                                    this.prune_stale_backups(cx)
                                                }),
                                            ))
                                        }),
                                )
                                .children(auto_rows.into_iter().map(|r| render_row(r, cx)))
                            }),
                    ),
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
        ws: i32,
        monitor: Option<&MonitorInfo>,
        windows: &[(usize, &WindowEntry)],
        live_match: &[Option<usize>],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme;
        let layout_name = self.selected_name().unwrap_or_default();
        let editable = !layout_name.is_empty() && edit::auto_layout(&layout_name).is_none();
        let is_filtered = self.selected_workspace == Some(ws);
        let first = windows[0].1;
        let ws_target_name = if first.workspace_name.is_empty() {
            ws.to_string()
        } else {
            first.workspace_name.clone()
        };
        let mon_target_name = monitor
            .map(|m| m.name.clone())
            .filter(|m| !m.is_empty())
            .or_else(|| (!first.monitor.is_empty()).then(|| first.monitor.clone()));
        let ws_short = if (-99..=-2).contains(&ws) {
            format!("S:{}", first.workspace_name)
        } else if ws < 0 {
            first.workspace_name.clone()
        } else {
            format!("WS {ws}")
        };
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

        let drop_ws_name = ws_target_name.clone();
        let drop_mon_name = mon_target_name.clone();
        div()
            .id(ElementId::NamedInteger(
                "hero-ws-card".into(),
                (ws as i64 + 20_000) as u64,
            ))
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
                        ws,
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
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.select_minimap_window(ws, i, cx)
                            }))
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
                    .id(ElementId::NamedInteger(
                        "hero-ws".into(),
                        (ws as i64 + 10_000) as u64,
                    ))
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_1()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_workspace_filter(ws, cx)
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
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
        let mut all_by_ws: BTreeMap<i32, Vec<(usize, &WindowEntry)>> = BTreeMap::new();
        for (i, w) in layout.windows.iter().enumerate() {
            all_by_ws.entry(w.workspace_id).or_default().push((i, w));
        }

        // Filtered workspaces for the window cards below.
        let mut by_workspace: BTreeMap<i32, Vec<(usize, &WindowEntry)>> = BTreeMap::new();
        for (i, w) in layout.windows.iter().enumerate() {
            if let Some(ws_filter) = self.selected_workspace {
                if w.workspace_id != ws_filter {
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
            by_workspace.entry(w.workspace_id).or_default().push((i, w));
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
                    // Auto-layout notice banner
                    .when_some(auto, |d, why| {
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
                                .bg(t.tint(t.yellow, 0.10))
                                .border_1()
                                .border_color(t.tint(t.yellow, 0.45))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(t.fg)
                                        .child(why),
                                )
                                .child(button(
                                    "keep-copy",
                                    "Keep a copy",
                                    t,
                                    false,
                                    false,
                                    cx.listener(|this, _, _, cx| this.keep_copy(cx)),
                                )),
                        )
                    })
                    // Hero Workspace Overview Strip grouped by monitor (left-to-right)
                    .when(!all_by_ws.is_empty(), |d| {
                        let multi_mon = monitor_order.len() > 1;
                        d.child(
                            div()
                                .w_full()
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
                                                .child(if multi_mon {
                                                    format!("MONITORS & WORKSPACES ({})", monitor_order.len())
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
                                    let mon_ws: Vec<(i32, &Vec<(usize, &WindowEntry)>)> = all_by_ws
                                        .iter()
                                        .filter(|(_, wins)| wins[0].1.monitor == *mon_name)
                                        .map(|(&ws, wins)| (ws, wins))
                                        .collect();
                                    let mon_col = monitor_color(mon_name);
                                    let mon_label = if mon_name.is_empty() {
                                        "Unassigned display".to_string()
                                    } else {
                                        format!("󰍹 {mon_name}")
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
                                                .child(tinted_pill(mon_label, mon_col, t))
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
                                                    let used_ws: HashSet<i32> =
                                                        all_by_ws.keys().copied().collect();
                                                    let base_ws = mon_ws
                                                        .iter()
                                                        .map(|(ws, _)| *ws)
                                                        .filter(|ws| *ws > 0)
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
                        let ws_title = if (-99..=-2).contains(&ws) {
                            format!("SPECIAL · {}", first.workspace_name)
                        } else if ws < 0 {
                            format!("NAMED · {}", first.workspace_name)
                        } else {
                            format!("WORKSPACE {ws}")
                        };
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
                                        d.child(tinted_pill(format!("󰍹 {mon_name}"), mon_col, t))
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
                                                .max_w(px(180.))
                                                .flex_shrink_0()
                                                .truncate()
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(t.fg_bright)
                                                .child(c.class.clone()),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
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
        let t = self.theme;
        let cfg = &self.config;
        let cfg_path = encore::config::config_path();

        let toggle_row = |id: &'static str,
                          title: &'static str,
                          desc: &'static str,
                          on: bool,
                          on_click: Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>| {
            div()
                .w_full()
                .min_w_0()
                .flex()
                .items_center()
                .gap_3()
                .px_3()
                .py_3()
                .rounded_md()
                .bg(t.bg_light)
                .border_1()
                .border_color(t.hairline())
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(t.fg_bright)
                                .child(title),
                        )
                        .child(div().text_xs().text_color(t.fg_dim).child(desc)),
                )
                .child(
                    div()
                        .id(id)
                        .flex_shrink_0()
                        .px_3()
                        .py_1()
                        .rounded_md()
                        .cursor_pointer()
                        .bg(if on {
                            t.tint(t.green, 0.20)
                        } else {
                            t.bg_dark
                        })
                        .border_1()
                        .border_color(if on {
                            t.tint(t.green, 0.55)
                        } else {
                            t.hairline()
                        })
                        .text_color(if on { t.green } else { t.fg_dim })
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .hover(|s| s.opacity(0.85))
                        .on_click(move |ev, w, cx| on_click(ev, w, cx))
                        .child(if on { "ON" } else { "OFF" }),
                )
        };

        let mut live_classes: Vec<String> = Vec::new();
        for c in &self.live_clients {
            if !c.class.is_empty()
                && !live_classes.contains(&c.class)
                && !cfg.ignore_classes.contains(&c.class)
            {
                live_classes.push(c.class.clone());
            }
        }
        live_classes.sort();

        let chip_section = |title: &'static str,
                            desc: &'static str,
                            list: ConfigList,
                            items: &[String],
                            presets: &[String],
                            cx: &mut Context<Self>| {
            let adding = self.editing == Some(Editing::ConfigAdd(list));
            let base_id: usize = match list {
                ConfigList::RelaunchForeground => 1000,
                ConfigList::IgnoreClasses => 2000,
                ConfigList::IgnoreTitles => 3000,
                ConfigList::TerminalClasses => 4000,
                ConfigList::CaptureEnv => 5000,
                ConfigList::NeverSignal => 6000,
            };
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_2()
                .px_3()
                .py_3()
                .rounded_md()
                .bg(t.bg_light)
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
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(t.fg_bright)
                                        .child(title),
                                )
                                .child(div().text_xs().text_color(t.fg_dim).child(desc)),
                        )
                        .child(small_button(
                            ElementId::NamedInteger("cfg-add".into(), base_id as u64),
                            "+ Add",
                            t,
                            cx.listener(move |this, _, window, cx| {
                                this.start_config_add(list, window, cx)
                            }),
                        )),
                )
                .when(adding, |d| {
                    d.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(input_box(t, self.input.clone()))
                            .child(small_button(
                                "cfg-add-apply",
                                "Add",
                                t,
                                cx.listener(|this, _, window, cx| this.submit_input(window, cx)),
                            ))
                            .child(small_button(
                                "cfg-add-cancel",
                                "Cancel",
                                t,
                                cx.listener(|this, _, window, cx| this.cancel_edit(window, cx)),
                            )),
                    )
                })
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .text_size(px(10.))
                                .font_weight(FontWeight::BOLD)
                                .text_color(t.fg_dim)
                                .mr_1()
                                .child("ACTIVE:"),
                        )
                        .when(items.is_empty(), |d| {
                            d.child(
                                div()
                                    .text_xs()
                                    .text_color(t.fg_dim)
                                    .child("None configured"),
                            )
                        })
                        .children(items.iter().enumerate().map(|(idx, val)| {
                            div()
                                .id(ElementId::NamedInteger(
                                    "cfg-chip".into(),
                                    (base_id + idx) as u64,
                                ))
                                .flex()
                                .items_center()
                                .gap_1()
                                .px_2()
                                .py(px(2.))
                                .rounded_sm()
                                .bg(t.tint(t.green, 0.14))
                                .border_1()
                                .border_color(t.tint(t.green, 0.40))
                                .text_xs()
                                .text_color(t.fg_bright)
                                .cursor_pointer()
                                .hover(move |s| {
                                    s.bg(t.tint(t.red, 0.16)).border_color(t.red)
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.remove_config_list_item(list, idx, cx)
                                }))
                                .child(div().text_color(t.green).child("✓"))
                                .child(val.clone())
                                .child(div().text_color(t.fg_dim).child("×"))
                        })),
                )
                .when(!presets.is_empty(), |d| {
                    let missing: Vec<String> = presets
                        .iter()
                        .filter(|p| !items.contains(p))
                        .cloned()
                        .collect();
                    d.when(!missing.is_empty(), |d| {
                        d.child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_1()
                                .pt(px(2.))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(t.fg_dim)
                                        .child("Suggestions (click to add):"),
                                )
                                .children(missing.into_iter().enumerate().map(|(pi, val)| {
                                    let val_clone = val.clone();
                                    div()
                                        .id(ElementId::NamedInteger(
                                            "cfg-preset".into(),
                                            (base_id + 500 + pi) as u64,
                                        ))
                                        .px_2()
                                        .py(px(1.))
                                        .rounded_sm()
                                        .bg(t.bg_dark)
                                        .border_1()
                                        .border_color(t.hairline())
                                        .text_xs()
                                        .text_color(t.fg_dim)
                                        .cursor_pointer()
                                        .hover(move |s| {
                                            s.bg(t.tint(t.accent, 0.18))
                                                .border_color(t.accent)
                                                .text_color(t.fg_bright)
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.add_config_list_item(list, val_clone.clone());
                                            cx.notify();
                                        }))
                                        .child(format!("+ {val}"))
                                })),
                        )
                    })
                })
        };

        let fg_presets: Vec<String> = ["nvim", "btop", "htop", "lazygit"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let title_presets: Vec<String> = ["Picture-in-Picture", "Open Files", "Save As"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let env_presets: Vec<String> = [
            "MOZ_ENABLE_WAYLAND",
            "GDK_BACKEND",
            "QT_QPA_PLATFORM",
            "NVIM_APPNAME",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();

        let has_custom_file = cfg_path.exists();
        let protected_count = DEFAULT_NEVER_SIGNAL
            .iter()
            .filter(|pat| !cfg.signal_anyway.iter().any(|p| p == *pat))
            .count()
            + cfg.never_signal.len();
        let adv_open = self.settings_advanced_open;
        let adv_summary = format!(
            "{} terminals · {} exit-protected · {} fg relaunch",
            cfg.terminal_classes.len(),
            protected_count,
            cfg.relaunch_foreground.len()
        );

        div()
            .id("settings-detail")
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
                    .gap_3()
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .text_xl()
                                            .text_color(t.fg_bright)
                                            .font_weight(FontWeight::BOLD)
                                            .child("Settings"),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .min_w_0()
                                            .font_family("monospace")
                                            .text_xs()
                                            .text_color(t.fg_dim)
                                            .child(format!("{}", cfg_path.display())),
                                    ),
                            )
                            .child(button(
                                "cfg-reset",
                                "Reset defaults",
                                t,
                                false,
                                false,
                                cx.listener(|this, _, _, cx| this.reset_config_defaults(cx)),
                            ))
                            .child(button(
                                "cfg-save",
                                "Save settings",
                                t,
                                true,
                                !self.config_dirty,
                                cx.listener(|this, _, _, cx| this.save_config(cx)),
                            )),
                    )
                    // Clear status banner explaining what is active & wired
                    .child(
                        div()
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .bg(if self.config_dirty {
                                t.tint(t.yellow, 0.12)
                            } else {
                                t.tint(t.green, 0.10)
                            })
                            .border_1()
                            .border_color(if self.config_dirty {
                                t.tint(t.yellow, 0.45)
                            } else {
                                t.tint(t.green, 0.35)
                            })
                            .text_xs()
                            .text_color(t.fg)
                            .child(if self.config_dirty {
                                "● Unsaved changes — click Save settings above to write config.toml. Changes apply automatically on the next save, restore, or monitor reflow."
                            } else if has_custom_file {
                                "✓ Active custom settings loaded from config.toml. Everything shown as ON or ✓ below is currently wired and active."
                            } else {
                                "✓ Using Encore's safe defaults — everything shown as ON or ✓ below is already wired and active out of the box. You only need to edit anything if you want custom behavior."
                            }),
                    )
                    .when_some(self.config_error.as_ref(), |d, err| {
                        d.child(
                            div()
                                .px_3()
                                .py_2()
                                .rounded_md()
                                .bg(t.tint(t.red, 0.12))
                                .border_1()
                                .border_color(t.tint(t.red, 0.5))
                                .text_xs()
                                .text_color(t.red)
                                .child(format!("Config parse error (showing defaults): {err}")),
                        )
                    })
                    // Section 1: Core Behavior
                    .child(
                        div()
                            .pt_1()
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(t.fg_dim)
                            .child("CORE BEHAVIOR"),
                    )
                    .child(toggle_row(
                        "toggle-monitor-profiles",
                        "Monitor profiles & sleep/wake reflow",
                        "Automatically maintains profile-<monitors> layouts and moves workspaces & windows back to their saved displays when docking, undocking, or waking from sleep.",
                        cfg.auto_monitor_profiles,
                        Box::new(cx.listener(|this, _, _, cx| {
                            this.config.auto_monitor_profiles =
                                !this.config.auto_monitor_profiles;
                            this.config_dirty = true;
                            this.close_warned = false;
                            cx.notify();
                        })),
                    ))
                    .child(toggle_row(
                        "toggle-herdr-sessions",
                        "Herdr session resume",
                        "Captures active local Herdr panes with exact per-pane session IDs (agy --resume, claude --resume, codex, opencode, tmux, zellij), parks herdr-core on exit, and resumes idle panes after reboot.",
                        cfg.restore_herdr_sessions,
                        Box::new(cx.listener(|this, _, _, cx| {
                            this.config.restore_herdr_sessions =
                                !this.config.restore_herdr_sessions;
                            this.config_dirty = true;
                            this.close_warned = false;
                            cx.notify();
                        })),
                    ))
                    .child(toggle_row(
                        "toggle-clean-exit",
                        "Clean browser restore (no 'Restore pages?' popup)",
                        "Marks Chromium-family profiles cleanly exited before restore so multi-window tabs reopen smoothly. Enable 'Continue where you left off' in your browser for full tab restore.",
                        cfg.mark_browser_clean_exit,
                        Box::new(cx.listener(|this, _, _, cx| {
                            this.config.mark_browser_clean_exit =
                                !this.config.mark_browser_clean_exit;
                            this.config_dirty = true;
                            this.close_warned = false;
                            cx.notify();
                        })),
                    ))
                    .child(toggle_row(
                        "toggle-mux-reattach",
                        "Auto-reattach tmux & zellij in standalone terminals",
                        "Reopens Foot, Ghostty, Kitty, or Alacritty windows running tmux or zellij directly back into their saved session on restore.",
                        cfg.reattach_multiplexers,
                        Box::new(cx.listener(|this, _, _, cx| {
                            this.config.reattach_multiplexers =
                                !this.config.reattach_multiplexers;
                            this.config_dirty = true;
                            this.close_warned = false;
                            cx.notify();
                        })),
                    ))
                    .child(toggle_row(
                        "toggle-special-ws",
                        "Include special (scratchpad) workspaces",
                        "Saves and restores windows open on Hyprland special:* scratchpad workspaces alongside regular workspaces.",
                        cfg.capture_special_workspaces,
                        Box::new(cx.listener(|this, _, _, cx| {
                            this.config.capture_special_workspaces =
                                !this.config.capture_special_workspaces;
                            this.config_dirty = true;
                            this.close_warned = false;
                            cx.notify();
                        })),
                    ))
                    // Section 2: Ignored Windows
                    .child(
                        div()
                            .pt_2()
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(t.fg_dim)
                            .child("IGNORED WINDOWS"),
                    )
                    .child(chip_section(
                        "Ignored window classes",
                        "Apps listed under ACTIVE are skipped when saving layouts (click an active ✓ chip to remove it). Suggestions show apps currently open on your desktop.",
                        ConfigList::IgnoreClasses,
                        &cfg.ignore_classes,
                        &live_classes,
                        cx,
                    ))
                    .child(chip_section(
                        "Ignored window titles",
                        "Transient dialogs or popups matched by title (supports trailing * wildcard). Click any ✓ chip to remove.",
                        ConfigList::IgnoreTitles,
                        &cfg.ignore_titles,
                        &title_presets,
                        cx,
                    ))
                    // Section 3: Collapsible Advanced Rules
                    .child(
                        div()
                            .id("toggle-advanced-settings")
                            .mt_2()
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .bg(t.bg_light)
                            .border_1()
                            .border_color(if adv_open {
                                t.tint(t.accent, 0.45)
                            } else {
                                t.hairline()
                            })
                            .cursor_pointer()
                            .hover(move |s| s.border_color(t.accent))
                            .flex()
                            .items_center()
                            .gap_2()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.settings_advanced_open = !this.settings_advanced_open;
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(t.fg_bright)
                                    .child(if adv_open {
                                        "▾ Advanced rules"
                                    } else {
                                        "▸ Advanced rules"
                                    }),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .text_xs()
                                    .text_color(t.fg_dim)
                                    .child(adv_summary),
                            )
                            .child(tinted_pill(
                                if adv_open { "Hide" } else { "Configure" },
                                t.fg_dim,
                                t,
                            )),
                    )
                    .when(adv_open, |d| {
                        d.child(chip_section(
                            "Relaunch foreground terminal programs",
                            "Optional: rerun specific CLI apps inside standalone terminals on restore. Most users don't need this — tmux, zellij, and Herdr panes are already handled by the Core toggles above.",
                            ConfigList::RelaunchForeground,
                            &cfg.relaunch_foreground,
                            &fg_presets,
                            cx,
                        ))
                        .child(chip_section(
                            "Terminal emulator classes",
                            "Built-in defaults already cover Ghostty, Foot, Kitty, Alacritty, WezTerm, Rio, Contour, and Konsole. Only add custom terminal classes here if yours isn't listed.",
                            ConfigList::TerminalClasses,
                            &cfg.terminal_classes,
                            &[],
                            cx,
                        ))
                        .child(chip_section(
                            "Extra captured environment variables",
                            "Optional: extra env vars copied from running apps and re-applied on relaunch (standard browser & Wayland desktop vars are already captured automatically).",
                            ConfigList::CaptureEnv,
                            &cfg.capture_env,
                            &env_presets,
                            cx,
                        ))
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .px_3()
                                .py_3()
                                .rounded_md()
                                .bg(t.bg_light)
                                .border_1()
                                .border_color(t.hairline())
                                .child(
                                    div()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(t.fg_bright)
                                        .child("Protected from SIGTERM on logout/reboot (built-in)"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(t.fg_dim)
                                        .child("Creative/document apps that might hold unsaved work. Checked (✓) apps are NOT signalled by `encore prepare-exit`; click any chip to toggle."),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_wrap()
                                        .gap_1()
                                        .children(DEFAULT_NEVER_SIGNAL.iter().enumerate().map(
                                            |(i, &pat)| {
                                                let protected =
                                                    !cfg.signal_anyway.iter().any(|p| p == pat);
                                                div()
                                                    .id(ElementId::NamedInteger(
                                                        "sig-builtin".into(),
                                                        i as u64,
                                                    ))
                                                    .px_2()
                                                    .py(px(2.))
                                                    .rounded_sm()
                                                    .cursor_pointer()
                                                    .text_xs()
                                                    .bg(if protected {
                                                        t.tint(t.green, 0.14)
                                                    } else {
                                                        t.bg_dark
                                                    })
                                                    .border_1()
                                                    .border_color(if protected {
                                                        t.tint(t.green, 0.40)
                                                    } else {
                                                        t.hairline()
                                                    })
                                                    .text_color(if protected {
                                                        t.fg_bright
                                                    } else {
                                                        t.fg_dim
                                                    })
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.toggle_builtin_never_signal(pat, cx)
                                                    }))
                                                    .child(if protected {
                                                        format!("✓ {pat}")
                                                    } else {
                                                        format!("○ {pat}")
                                                    })
                                            },
                                        )),
                                ),
                        )
                        .child(chip_section(
                            "Additional exit-protected apps (never_signal)",
                            "Extra window classes that `encore prepare-exit` will not send SIGTERM to.",
                            ConfigList::NeverSignal,
                            &cfg.never_signal,
                            &[],
                            cx,
                        ))
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .px_3()
                                .py_3()
                                .rounded_md()
                                .bg(t.bg_light)
                                .border_1()
                                .border_color(t.hairline())
                                .child(
                                    div()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(t.fg_bright)
                                        .child("Built-in multi-window app commands (read-only reference)"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(t.fg_dim)
                                        .child("Used automatically when restoring multiple windows of these apps; override under [new_window_commands] in config.toml."),
                                )
                                .children(new_window::BUILTIN.iter().map(|(cls, argv)| {
                                    div()
                                        .font_family("monospace")
                                        .text_xs()
                                        .text_color(t.fg)
                                        .child(format!("{cls}  →  {}", argv.join(" ")))
                                })),
                        )
                    }),
            )
            .into_any_element()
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
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(t.fg_bright)
                                            .child(headline),
                                    )
                                    .when(!w.title.is_empty(), |d| {
                                        d.child(
                                            div()
                                                .max_w(px(150.))
                                                .flex_shrink_0()
                                                .truncate()
                                                .text_xs()
                                                .text_color(t.fg_dim)
                                                .child(w.class.clone()),
                                        )
                                    })
                                    .when(w.floating, |d| d.child(tinted_pill("float", t.accent, t)))
                                    .when(w.pinned, |d| d.child(tinted_pill("pin", t.yellow, t)))
                                    .when(w.fullscreen > 0, |d| {
                                        d.child(tinted_pill(fs_label, t.yellow, t))
                                    })
                                    .when_some(w.group, |d, gid| {
                                        d.child(tinted_pill(format!("󰓩 group {gid}"), t.accent, t))
                                    })
                                    .when_some(
                                        w.launch
                                            .terminal
                                            .as_ref()
                                            .and_then(|th| th.multiplexer.clone()),
                                        |d, mux| {
                                            d.child(tinted_pill(format!("󰆍 {mux}"), t.green, t))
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
                                                "󰆍 1 session".to_string()
                                            } else {
                                                format!("󰆍 {active} sessions")
                                            };
                                            d.child(tinted_pill(lbl, t.green, t))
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
                                .when(w.workspace_id >= 0, |d| {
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
        let switch_label: SharedString = if self.restoring {
            "Switching…".into()
        } else if self.selected_name().as_deref() == Some(store::PREVIOUS) {
            "󰕌 Switch back".into()
        } else {
            "󰯍 Switch".into()
        };
        let switch_disabled = self.restoring || dirty || !has_selection;

        let switch_pending = current.filter(|l| {
            self.confirm_switch.as_deref() == Some(l.name.as_str()) && !self.restoring
        });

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
                                )),
                        )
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
            .child(
                div()
                    .w_full()
                    .flex()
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
                        "Save current…",
                        t,
                        false,
                        false,
                        cx.listener(|this, _, window, cx| this.start_save_snapshot(window, cx)),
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
                                cx.listener(|this, _, window, cx| this.save_edits(window, cx)),
                            ))
                            .child(button(
                                "discard-edits",
                                "Discard",
                                t,
                                false,
                                false,
                                cx.listener(|this, _, window, cx| this.discard_edits(window, cx)),
                            ))
                    })
                    .child(div().flex_1())
                    .child(pill_toggle(
                        "opt-all",
                        if self.restore_all {
                            "Mode: Launch all"
                        } else {
                            "Mode: Missing only"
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
                            "Rebuild tiling: On"
                        } else {
                            "Rebuild tiling: Off"
                        },
                        self.restore_arrange,
                        t,
                        cx.listener(|this, _, _, cx| {
                            this.restore_arrange = !this.restore_arrange;
                            cx.notify();
                        }),
                    ))
                    .child(button_str(
                        "switch",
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
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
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
                            .text_xs()
                            .text_color(if self.status_ok { t.fg_dim } else { t.red })
                            .child(self.status.clone()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .text_color(t.fg_dim)
                            .child("Ctrl+S save · Ctrl+F filter · F2 rename · Ctrl+, settings"),
                    ),
            )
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

fn button_str(
    id: impl Into<ElementId>,
    label: SharedString,
    t: Theme,
    primary: bool,
    busy: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .flex_shrink_0()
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
        .child(label)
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

fn main() {
    Application::new().run(|cx: &mut App| {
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
            |window, cx| {
                window.set_window_title("Encore");
                let manager = cx.new(|cx| Manager::new(window, cx));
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
