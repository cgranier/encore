//! Encore layout manager: a GPUI window that lists saved layouts, previews
//! workspace geometry and live-session diffs, edits per-window settings and
//! `config.toml`, and restores layouts with live progress.
//! Colors follow the active Omarchy theme.

mod describe;
mod edit;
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
    actions, div, prelude::*, px, size, AnyElement, App, Application, Bounds, ClickEvent, Context,
    ElementId, Entity, FocusHandle, Focusable, FontWeight, KeyBinding, SharedString, Subscription,
    TitlebarOptions, Window, WindowBounds, WindowOptions,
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
    /// Local time it ended, `HH:MM`.
    at: String,
    /// The report's sections, or why the restore failed as a whole.
    result: Result<Vec<report::Section>, String>,
}

/// What the text field is editing.
#[derive(Clone, PartialEq, Eq)]
enum Editing {
    /// The launch command of window `index` of a layout.
    Command { layout: String, index: usize },
    /// A layout's name.
    Rename { layout: String },
    /// Prompting for a new snapshot name.
    SaveAs,
    /// Filtering layouts and windows.
    Filter,
    /// Adding an item to a config list in Settings.
    ConfigAdd(ConfigList),
}

struct Manager {
    theme: Theme,
    theme_watch: ThemeWatch,
    view: ViewMode,
    layouts: Vec<Layout>,
    selected: usize,
    active_restored: Option<String>,
    watcher_running: bool,
    live_clients: Vec<Client>,
    layouts_mtime: Option<SystemTime>,
    filter_query: String,
    status: SharedString,
    status_ok: bool,
    /// True while a restore runs; further Restore clicks are ignored.
    restoring: bool,
    restore_progress: Option<String>,
    /// Restore options configurable from the footer.
    restore_all: bool,
    restore_arrange: bool,
    /// Editable config draft for the Settings panel.
    config: Config,
    config_dirty: bool,
    config_error: Option<String>,
    /// Layouts with edits, by name. Kept across selection changes and
    /// Refresh until saved or discarded.
    drafts: HashMap<String, Draft>,
    /// The one text field, moved to whichever row/prompt is being edited.
    input: Entity<TextInput>,
    editing: Option<Editing>,
    /// Layout whose Delete was clicked and awaits confirmation.
    confirm_delete: Option<String>,
    /// Set by a close request refused for unsaved edits; a second one
    /// closes.
    close_warned: bool,
    /// Rows showing their whole command, by layout name and window index.
    expanded: HashSet<(String, usize)>,
    /// Window row highlighted by clicking a tile in the workspace minimap.
    highlighted: Option<(String, usize)>,
    /// What the last restore started from this window did.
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
            view: ViewMode::Layouts,
            layouts: Vec::new(),
            selected: 0,
            active_restored: None,
            watcher_running: false,
            live_clients: Vec::new(),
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
            drafts: HashMap::new(),
            input,
            editing: None,
            confirm_delete: None,
            close_warned: false,
            expanded: HashSet::new(),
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

    /// The selected layout as shown: with its unsaved edits, if any.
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

    /// The selected layout's draft, made on first use. `None` for a layout
    /// that is not edited in place.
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
        let colors = theme.input_colors();
        self.input.update(cx, |i, cx| {
            i.colors = colors;
            cx.notify();
        });
        cx.notify();
    }

    /// Periodically check theme, watcher/active status, live clients, and
    /// external layout changes (e.g. from `encore watch` or `encore-menu`).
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
        match capture::snapshot(&name).and_then(|l| store::save(&l)) {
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
        let found = snap
            .windows
            .into_iter()
            .find(|w| {
                w.pid == c.pid
                    && w.class == c.class
                    && w.workspace_id == c.workspace.id
                    && w.at == c.at
            })
            .or_else(|| None);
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

    fn select_minimap_window(&mut self, i: usize, cx: &mut Context<Self>) {
        if let Some(name) = self.selected_name() {
            let key = (name, i);
            if self.highlighted.as_ref() == Some(&key) {
                self.highlighted = None;
            } else {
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
                    format!("saved settings to {}", encore::config::config_path().display()),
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
        self.set_status("reset settings to defaults (click Save settings to write)", true);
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
        if self.restoring {
            return;
        }
        let Some(layout) = self.layouts.get(self.selected).cloned() else {
            return;
        };
        if self.dirty(&layout.name) {
            self.set_status(
                format!(
                    "`{}` has unsaved edits; save or discard them before restoring",
                    layout.name
                ),
                false,
            );
            cx.notify();
            return;
        }
        let opts = restore::Options {
            missing_only: !self.restore_all,
            arrange: self.restore_arrange,
            ..Default::default()
        };
        self.restoring = true;
        self.restore_progress = Some(format!("Starting restore of `{}`…", layout.name));
        self.set_status(format!("restoring `{}`…", layout.name), true);
        cx.notify();

        let (tx, rx) = mpsc::channel::<RestoreEvent>();
        let (done_tx, done_rx) = mpsc::channel::<anyhow::Result<restore::Report>>();
        let name = layout.name.clone();
        std::thread::spawn(move || {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                restore::restore_with_progress(&layout, &opts, |ev| {
                    let _ = tx.send(ev);
                })
            }))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("restore panicked")));
            let _ = done_tx.send(res);
        });

        cx.spawn(async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
            let mut latest: Option<String> = None;
            while let Ok(ev) = rx.try_recv() {
                latest = Some(match ev {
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
                });
            }
            if let Ok(result) = done_rx.try_recv() {
                let _ = this.update(cx, |this, cx| {
                    this.restoring = false;
                    this.restore_progress = None;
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
                            let text = format!("restore failed: {e:#}");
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
            .filter(|(_, l)| !is_auto_kind(&l.name))
            .collect();
        let auto_rows: Vec<(usize, &Layout)> = matching
            .iter()
            .copied()
            .filter(|(_, l)| is_auto_kind(&l.name))
            .collect();

        let render_row = |(i, l): (usize, &Layout), cx: &mut Context<Self>| {
            let selected = self.view == ViewMode::Layouts && i == self.selected;
            let dirty = self.dirty(&l.name);
            let active = self.active_restored.as_deref() == Some(l.name.as_str());
            let skipped = l.name == "last-skipped";
            let when = l
                .saved_at
                .with_timezone(&chrono::Local)
                .format("%b %-d, %H:%M");
            div()
                .id(ElementId::NamedInteger("layout".into(), i as u64))
                .px_4()
                .py_2()
                .cursor_pointer()
                .border_l_2()
                .border_color(if selected { t.accent } else { t.bg_dark })
                .when(selected, |d| d.bg(t.selection))
                .hover(move |s| s.bg(t.bg_light))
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
                                .text_color(if selected { t.fg_bright } else { t.fg })
                                .child(l.name.clone()),
                        )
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
                            d.child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .text_color(t.red)
                                    .child("skipped"),
                            )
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
                        .truncate()
                        .text_xs()
                        .text_color(t.fg_dim)
                        .child(format!("{} windows · {when}", l.windows.len())),
                )
        };

        let is_filtering = matches!(self.editing, Some(Editing::Filter));
        let settings_active = self.view == ViewMode::Settings;

        div()
            .w(px(240.))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .bg(t.bg_dark)
            .border_r_1()
            .border_color(t.muted)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_4()
                    .py_3()
                    .border_b_1()
                    .border_color(t.muted)
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_color(t.fg_bright)
                            .font_weight(FontWeight::BOLD)
                            .child("󰕮")
                            .child("Encore"),
                    )
                    .child(
                        div()
                            .id("open-settings")
                            .text_xs()
                            .px_2()
                            .py(px(2.))
                            .rounded_sm()
                            .cursor_pointer()
                            .bg(if settings_active { t.accent } else { t.bg_light })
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
                    .px_4()
                    .py_2()
                    .border_b_1()
                    .border_color(t.bg_light)
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .text_color(if self.watcher_running { t.green } else { t.fg_dim })
                            .child(if self.watcher_running {
                                "● Watcher running"
                            } else {
                                "○ Watcher stopped"
                            }),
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
                        .border_color(t.muted)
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
                            .flex()
                            .flex_col()
                            .when(!saved_rows.is_empty(), |d| {
                                d.child(
                                    div()
                                        .px_4()
                                        .pt_3()
                                        .pb_1()
                                        .text_xs()
                                        .text_color(t.fg_dim)
                                        .font_weight(FontWeight::BOLD)
                                        .child("SAVED LAYOUTS"),
                                )
                                .children(saved_rows.into_iter().map(|r| render_row(r, cx)))
                            })
                            .when(!auto_rows.is_empty(), |d| {
                                d.child(
                                    div()
                                        .px_4()
                                        .pt_3()
                                        .pb_1()
                                        .text_xs()
                                        .text_color(t.fg_dim)
                                        .font_weight(FontWeight::BOLD)
                                        .child("AUTOSAVE & BACKUPS"),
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
            .px_4()
            .py_3()
            .border_t_1()
            .border_color(t.muted);

        if matches!(self.editing, Some(Editing::SaveAs)) {
            return bar
                .child(div().text_xs().text_color(t.fg_dim).child("Save current session as"))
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
                .gap_2()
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

    fn workspace_minimap(
        &self,
        monitor: Option<&MonitorInfo>,
        windows: &[(usize, &WindowEntry)],
        live_match: &[Option<usize>],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme;
        let layout_name = self.selected_name().unwrap_or_default();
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
        let box_h: f32 = (box_w * (mh / mw)).clamp(64.0, 112.0);
        let sx = box_w / mw;
        let sy = box_h / mh;

        div()
            .relative()
            .w(px(box_w))
            .h(px(box_h))
            .flex_shrink_0()
            .rounded_sm()
            .bg(t.bg_dark)
            .border_1()
            .border_color(t.muted)
            .overflow_hidden()
            .children(windows.iter().map(|&(i, w)| {
                let rx = ((w.at[0] as f32 - mx) * sx).clamp(0.0, box_w - 6.0);
                let ry = ((w.at[1] as f32 - my) * sy).clamp(0.0, box_h - 6.0);
                let rw = ((w.size[0] as f32) * sx).clamp(6.0, box_w - rx);
                let rh = ((w.size[1] as f32) * sy).clamp(6.0, box_h - ry);
                let is_open = live_match.get(i).copied().flatten().is_some();
                let is_hl = self.highlighted.as_ref() == Some(&(layout_name.clone(), i));
                let border = if is_hl {
                    t.yellow
                } else if w.disabled {
                    t.fg_dim
                } else if w.floating {
                    t.accent
                } else if is_open {
                    t.green
                } else {
                    t.muted
                };
                let tile_label = (rw >= 38.0 && rh >= 18.0).then(|| short_class(&w.class));
                div()
                    .id(ElementId::NamedInteger("minimap-tile".into(), i as u64))
                    .absolute()
                    .left(px(rx))
                    .top(px(ry))
                    .w(px(rw))
                    .h(px(rh))
                    .px(px(2.))
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .rounded(px(2.))
                    .bg(if is_hl {
                        t.selection
                    } else if w.floating {
                        t.selection
                    } else {
                        t.bg_light
                    })
                    .border_1()
                    .border_color(border)
                    .when(w.disabled, |d| d.opacity(0.4))
                    .hover(move |s| s.border_color(t.accent))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_minimap_window(i, cx)
                    }))
                    .when_some(tile_label, |d, lbl| {
                        d.child(
                            div()
                                .w_full()
                                .min_w_0()
                                .truncate()
                                .text_size(px(9.))
                                .text_color(t.fg_dim)
                                .child(lbl),
                        )
                    })
            }))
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
                .child(div().text_lg().text_color(t.fg_bright).child("󰕮 No layouts yet"))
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

        // Compare layout windows against live Hyprland session.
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

        let mut by_workspace: BTreeMap<i32, Vec<(usize, &WindowEntry)>> = BTreeMap::new();
        for (i, w) in layout.windows.iter().enumerate() {
            if !query.is_empty()
                && !w.class.to_ascii_lowercase().contains(&query)
                && !w.title.to_ascii_lowercase().contains(&query)
                && !layout.name.to_ascii_lowercase().contains(&query)
            {
                continue;
            }
            by_workspace.entry(w.workspace_id).or_default().push((i, w));
        }

        let open_count = live_match.iter().filter(|m| m.is_some()).count();
        let monitors = layout
            .monitors
            .iter()
            .map(|m| format!("{} {}×{}", m.name, m.width, m.height))
            .collect::<Vec<_>>()
            .join(", ");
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
                    .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex_shrink_0()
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
                                    .text_lg()
                                    .text_color(t.fg_bright)
                                    .font_weight(FontWeight::BOLD)
                                    .child(layout.name.clone()),
                            )
                            .when(
                                self.active_restored.as_deref() == Some(layout.name.as_str()),
                                |d| {
                                    d.child(
                                        div()
                                            .flex_shrink_0()
                                            .text_xs()
                                            .px_2()
                                            .rounded_sm()
                                            .bg(t.bg_light)
                                            .text_color(t.green)
                                            .child("✓ active"),
                                    )
                                },
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .px_2()
                                    .rounded_sm()
                                    .bg(t.bg_light)
                                    .text_color(t.fg)
                                    .child(format!(
                                        "{open_count}/{} open",
                                        layout.windows.len()
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(t.fg_dim)
                            .child(format!("Saved {saved} · {monitors}")),
                    ),
            )
            .when_some(self.restore_progress.as_ref(), |d, msg| {
                d.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .overflow_hidden()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .bg(t.selection)
                        .border_1()
                        .border_color(t.accent)
                        .text_xs()
                        .text_color(t.fg_bright)
                        .child(msg.clone()),
                )
            })
            .when_some(self.last_restore.as_ref(), |d, lr| {
                d.child(self.restore_panel(lr, cx))
            })
            .when_some(auto, |d, why| {
                d.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .overflow_hidden()
                        .flex()
                        .items_center()
                        .gap_3()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .border_1()
                        .border_color(t.yellow)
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
                let mon_info = layout.monitors.iter().find(|m| m.name == mon_name);
                let minimap = self.workspace_minimap(mon_info, &windows, &live_match, cx);

                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .items_end()
                            .gap_3()
                            .child(minimap)
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(t.accent)
                                                    .child(ws_title),
                                            )
                                            .when(!layout_mode.is_empty(), |d| {
                                                d.child(
                                                    div()
                                                        .text_xs()
                                                        .px_1()
                                                        .rounded_sm()
                                                        .bg(t.bg_light)
                                                        .text_color(t.fg_dim)
                                                        .child(layout_mode.to_string()),
                                                )
                                            })
                                            .when(!mon_name.is_empty(), |d| {
                                                d.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(t.fg_dim)
                                                        .child(mon_name),
                                                )
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(t.fg_dim)
                                            .child(format!("{} window(s) · click tile to highlight", windows.len())),
                                    ),
                            ),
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
            .when(!unlisted_live.is_empty(), |d| {
                let editable = auto.is_none();
                d.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .pt_2()
                        .border_t_1()
                        .border_color(t.muted)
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
                            div()
                                .w_full()
                                .min_w_0()
                                .overflow_hidden()
                                .flex()
                                .items_center()
                                .gap_2()
                                .px_3()
                                .py_1()
                                .rounded_sm()
                                .bg(t.bg_dark)
                                .child(
                                    div()
                                        .max_w(px(180.))
                                        .flex_shrink_0()
                                        .truncate()
                                        .text_xs()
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
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_xs()
                                        .text_color(t.fg_dim)
                                        .child(format!("ws {}", c.workspace.name)),
                                )
                                .when(editable, |d| {
                                    d.child(small_button(
                                        ElementId::NamedInteger("add-live".into(), cidx as u64),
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
                .overflow_hidden()
                .flex()
                .items_center()
                .gap_3()
                .px_3()
                .py_2()
                .rounded_md()
                .bg(t.bg_light)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(div().text_color(t.fg_bright).child(title))
                        .child(div().text_xs().text_color(t.fg_dim).child(desc)),
                )
                .child(
                    div()
                        .id(id)
                        .flex_shrink_0()
                        .px_3()
                        .py_1()
                        .rounded_sm()
                        .cursor_pointer()
                        .bg(if on { t.green } else { t.muted })
                        .text_color(if on { t.bg } else { t.fg_bright })
                        .text_xs()
                        .font_weight(FontWeight::BOLD)
                        .hover(|s| s.opacity(0.85))
                        .on_click(move |ev, w, cx| on_click(ev, w, cx))
                        .child(if on { "ON" } else { "OFF" }),
                )
        };

        // Distinct live window classes for "Pick from running windows".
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
                .overflow_hidden()
                .flex()
                .flex_col()
                .gap_2()
                .px_3()
                .py_3()
                .rounded_md()
                .bg(t.bg_light)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .flex()
                                .flex_col()
                                .child(div().text_color(t.fg_bright).child(title))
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
                        .gap_1()
                        .when(items.is_empty(), |d| {
                            d.child(div().text_xs().text_color(t.fg_dim).child("(none)"))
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
                                .bg(t.bg_dark)
                                .border_1()
                                .border_color(t.muted)
                                .text_xs()
                                .text_color(t.fg_bright)
                                .cursor_pointer()
                                .hover(move |s| s.border_color(t.red))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.remove_config_list_item(list, idx, cx)
                                }))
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
                                .child(div().text_xs().text_color(t.fg_dim).child("Quick add:"))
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
                                        .border_1()
                                        .border_color(t.muted)
                                        .text_xs()
                                        .text_color(t.fg)
                                        .cursor_pointer()
                                        .hover(move |s| s.bg(t.muted).text_color(t.fg_bright))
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

        let fg_presets: Vec<String> = ["nvim", "btop", "htop", "lazygit", "tmux", "zellij", "agy"]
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
                                    .text_lg()
                                    .text_color(t.fg_bright)
                                    .font_weight(FontWeight::BOLD)
                                    .child("Settings"),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .truncate()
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
            .when_some(self.config_error.as_ref(), |d, err| {
                d.child(
                    div()
                        .px_3()
                        .py_2()
                        .rounded_md()
                        .border_1()
                        .border_color(t.red)
                        .text_xs()
                        .text_color(t.red)
                        .child(format!("Config parse error (showing defaults): {err}")),
                )
            })
            .child(toggle_row(
                "toggle-special-ws",
                "Capture special (scratchpad) workspaces",
                "Include windows open on special:* scratchpad workspaces when saving layouts.",
                cfg.capture_special_workspaces,
                Box::new(cx.listener(|this, _, _, cx| {
                    this.config.capture_special_workspaces =
                        !this.config.capture_special_workspaces;
                    this.config_dirty = true;
                    this.close_warned = false;
                    cx.notify();
                })),
            ))
            .child(toggle_row(
                "toggle-clean-exit",
                "Mark Chromium-family browser profiles cleanly exited",
                "Sets profile.exit_type = Normal before restore so tabs reopen without the Restore pages? prompt.",
                cfg.mark_browser_clean_exit,
                Box::new(cx.listener(|this, _, _, cx| {
                    this.config.mark_browser_clean_exit = !this.config.mark_browser_clean_exit;
                    this.config_dirty = true;
                    this.close_warned = false;
                    cx.notify();
                })),
            ))
            .child(chip_section(
                "Relaunch foreground terminal programs",
                "Programs automatically rerun inside their terminal on restore (supports trailing * globs). Click any chip to remove.",
                ConfigList::RelaunchForeground,
                &cfg.relaunch_foreground,
                &fg_presets,
                cx,
            ))
            .child(chip_section(
                "Ignored window classes",
                "Window classes (or prefix*) skipped during capture. Quick-add shows classes currently open on your desktop.",
                ConfigList::IgnoreClasses,
                &cfg.ignore_classes,
                &live_classes,
                cx,
            ))
            .child(chip_section(
                "Ignored window titles",
                "Window titles (or prefix*) skipped during capture (useful for dialogs sharing an app's class).",
                ConfigList::IgnoreTitles,
                &cfg.ignore_titles,
                &title_presets,
                cx,
            ))
            .child(chip_section(
                "Terminal emulator classes",
                "Window classes treated as terminals so their shell working directory and foreground app are captured.",
                ConfigList::TerminalClasses,
                &cfg.terminal_classes,
                &[],
                cx,
            ))
            .child(chip_section(
                "Extra captured environment variables",
                "Additional env vars preserved from each process and restored on relaunch.",
                ConfigList::CaptureEnv,
                &cfg.capture_env,
                &env_presets,
                cx,
            ))
            // Built-in SIGTERM protection toggles + custom additions
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .px_3()
                    .py_3()
                    .rounded_md()
                    .bg(t.bg_light)
                    .child(
                        div()
                            .text_color(t.fg_bright)
                            .child("Protected from SIGTERM on prepare-exit (built-in)"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(t.fg_dim)
                            .child("Click a built-in pattern to toggle whether `encore prepare-exit` skips sending SIGTERM to it."),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_1()
                            .children(DEFAULT_NEVER_SIGNAL.iter().enumerate().map(|(i, &pat)| {
                                let protected = !cfg.signal_anyway.iter().any(|p| p == pat);
                                div()
                                    .id(ElementId::NamedInteger("sig-builtin".into(), i as u64))
                                    .px_2()
                                    .py(px(2.))
                                    .rounded_sm()
                                    .cursor_pointer()
                                    .text_xs()
                                    .bg(if protected { t.selection } else { t.bg_dark })
                                    .border_1()
                                    .border_color(if protected { t.accent } else { t.muted })
                                    .text_color(if protected { t.fg_bright } else { t.fg_dim })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle_builtin_never_signal(pat, cx)
                                    }))
                                    .child(if protected {
                                        format!("✓ {pat}")
                                    } else {
                                        format!("○ {pat}")
                                    })
                            })),
                    ),
            )
            .child(chip_section(
                "Additional do-not-signal patterns (never_signal)",
                "Extra apps `encore prepare-exit` will not send SIGTERM to.",
                ConfigList::NeverSignal,
                &cfg.never_signal,
                &[],
                cx,
            ))
            // Built-in multi-window commands reference
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .px_3()
                    .py_3()
                    .rounded_md()
                    .bg(t.bg_light)
                    .child(
                        div()
                            .text_color(t.fg_bright)
                            .child("Built-in multi-window app commands"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(t.fg_dim)
                            .child("Used automatically for secondary windows; customize under [new_window_commands] in config.toml."),
                    )
                    .children(new_window::BUILTIN.iter().map(|(cls, argv)| {
                        div()
                            .text_xs()
                            .text_color(t.fg)
                            .child(format!("{cls}  →  {}", argv.join(" ")))
                    })),
            ),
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
            .flex()
            .flex_col()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(t.muted)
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
        let name = self.selected_name().unwrap_or_default();
        let editing = self.editing.as_ref().is_some_and(|e| {
            *e == Editing::Command {
                layout: name.clone(),
                index: i,
            }
        });
        let expanded = self.expanded.contains(&(name.clone(), i));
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
            1 => "max",
            2 | 3 => "full",
            _ => "normal",
        };

        div()
            .w_full()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .gap_1()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(if highlighted { t.selection } else { t.bg_light })
            .border_l_2()
            .border_color(if highlighted {
                t.accent
            } else if changed {
                t.yellow
            } else {
                t.bg_light
            })
            .when(w.disabled, |d| d.opacity(0.6))
            // Top line: class, title, live status pill, geometry badge
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .max_w(px(190.))
                            .flex_shrink_0()
                            .truncate()
                            .text_color(t.fg_bright)
                            .font_weight(FontWeight::MEDIUM)
                            .child(w.class.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(t.fg)
                            .child(w.title.clone()),
                    )
                    .when_some(live_client, |d, c| {
                        d.child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .px_1()
                                .rounded_sm()
                                .bg(t.bg_dark)
                                .text_color(t.green)
                                .child(format!("● Open · ws {}", c.workspace.name)),
                        )
                    })
                    .when(live_client.is_none() && how.method.launched(), |d| {
                        d.child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .px_1()
                                .rounded_sm()
                                .bg(t.bg_dark)
                                .text_color(t.accent)
                                .child("○ Missing"),
                        )
                    })
                    .when(!editable && w.floating, |d| {
                        d.child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .px_1()
                                .rounded_sm()
                                .bg(t.muted)
                                .text_color(t.fg_bright)
                                .child(format!("float {}×{}", w.size[0], w.size[1])),
                        )
                    })
                    .when(!editable && w.pinned, |d| {
                        d.child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .px_1()
                                .rounded_sm()
                                .bg(t.muted)
                                .text_color(t.fg_bright)
                                .child("pin"),
                        )
                    })
                    .when(!editable && w.fullscreen > 0, |d| {
                        d.child(
                            div()
                                .flex_shrink_0()
                                .text_xs()
                                .px_1()
                                .rounded_sm()
                                .bg(t.muted)
                                .text_color(t.fg_bright)
                                .child(fs_label),
                        )
                    }),
            )
            // Action / edit bar (when editable, or quick "Always relaunch" button)
            .when(editable || fg_to_allow.is_some(), |d| {
                d.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_1()
                        .when(editable && w.workspace_id >= 0, |d| {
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
                        .when(editable, |d| {
                            d.child(pill_toggle(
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
                                cx.listener(move |this, _, _, cx| this.toggle_window_pinned(i, cx)),
                            ))
                            .child(pill_toggle(
                                ElementId::NamedInteger("fs".into(), i as u64),
                                fs_label,
                                w.fullscreen > 0,
                                t,
                                cx.listener(move |this, _, _, cx| {
                                    this.cycle_window_fullscreen(i, cx)
                                }),
                            ))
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
                            .when(!editing, |d| {
                                d.child(small_button(
                                    ElementId::NamedInteger("edit".into(), i as u64),
                                    "Edit command",
                                    t,
                                    cx.listener(move |this, _, window, cx| {
                                        this.start_edit_command(i, window, cx)
                                    }),
                                ))
                            })
                            .child(small_button(
                                ElementId::NamedInteger("remove-win".into(), i as u64),
                                "Remove",
                                t,
                                cx.listener(move |this, _, _, cx| this.remove_window(i, cx)),
                            ))
                        })
                        .when_some(fg_to_allow, |d, prog| {
                            let label: SharedString = format!("Always relaunch `{prog}`").into();
                            d.child(
                                div()
                                    .id(ElementId::NamedInteger("allow-fg".into(), i as u64))
                                    .flex_shrink_0()
                                    .text_xs()
                                    .px_2()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(t.accent)
                                    .text_color(t.accent)
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(t.accent).text_color(t.bg))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.always_relaunch_program(prog.clone(), cx)
                                    }))
                                    .child(label),
                            )
                        }),
                )
            })
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(if how.method.launched() {
                        t.fg
                    } else {
                        t.yellow
                    })
                    .child(how.text),
            )
            .when(!editing, |d| {
                d.child(
                    div()
                        .id(ElementId::NamedInteger("command".into(), i as u64))
                        .w_full()
                        .min_w_0()
                        .overflow_hidden()
                        .text_xs()
                        .text_color(t.fg_dim)
                        .cursor_pointer()
                        .when(!expanded, |d| d.truncate())
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_expanded(i, cx)))
                        .child(format!("{} {command}", if expanded { "▾" } else { "▸" })),
                )
            })
            .when(editing, |d| {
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
                            cx.listener(|this, _, window, cx| this.submit_input(window, cx)),
                        ))
                        .child(small_button(
                            "clear-command",
                            "No override",
                            t,
                            cx.listener(|this, _, window, cx| this.clear_command(window, cx)),
                        ))
                        .child(small_button(
                            "cancel-command",
                            "Cancel",
                            t,
                            cx.listener(|this, _, window, cx| this.cancel_edit(window, cx)),
                        )),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(t.fg_dim)
                        .child("Enter applies, Escape cancels. An empty field, or the recorded command unchanged, means no override. Nothing is written until Save edits."),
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

        // Compute live missing vs launchable counts for an unmistakable Restore CTA.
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

        div()
            .w_full()
            .flex()
            .flex_col()
            .bg(t.bg_dark)
            .border_t_1()
            .border_color(t.muted)
            // Primary action bar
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
                        d.child(div().w(px(6.)))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .text_color(t.yellow)
                                    .child(format!("{changed} edited")),
                            )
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
                        "restore",
                        restore_label,
                        t,
                        true,
                        restore_disabled,
                        cx.listener(|this, _, _, cx| this.restore_selected(cx)),
                    )),
            )
            // Slim full-width status bar (never collides with action buttons)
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
                    .border_color(t.bg_light)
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

fn short_class(class: &str) -> String {
    if let Some(rest) = class.strip_prefix("chrome-") {
        rest.split('.').next().unwrap_or(rest).to_string()
    } else if let Some(last) = class.rsplit('.').next() {
        last.to_string()
    } else {
        class.to_string()
    }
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
        .bg(if primary { t.accent } else { t.muted })
        .text_color(if primary { t.bg } else { t.fg_bright })
        .when(busy, |d| d.opacity(0.5).cursor_default())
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
    div()
        .id(id)
        .flex_shrink_0()
        .px_3()
        .py_1()
        .rounded_md()
        .bg(if primary { t.accent } else { t.muted })
        .text_color(if primary { t.bg } else { t.fg_bright })
        .when(busy, |d| d.opacity(0.5).cursor_default())
        .when(!busy, |d| {
            d.cursor_pointer()
                .hover(|s| s.opacity(0.85))
                .on_click(on_click)
        })
        .child(label)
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
        .rounded_sm()
        .border_1()
        .border_color(if active { t.accent } else { t.muted })
        .bg(if active { t.selection } else { t.bg_dark })
        .text_color(if active { t.fg_bright } else { t.fg_dim })
        .cursor_pointer()
        .hover(move |s| s.border_color(t.accent))
        .on_click(on_click)
        .child(label)
}

/// The text field in its frame.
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
        .rounded_sm()
        .border_1()
        .border_color(t.muted)
        .text_color(t.fg)
        .cursor_pointer()
        .hover(move |s| s.bg(t.muted).text_color(t.fg_bright))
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
