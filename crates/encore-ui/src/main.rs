//! Encore layout manager: a GPUI window that lists saved layouts, shows the
//! windows each one would restore, and can save or restore from the footer.
//! Per window, the launch command override and the disabled flag can be
//! edited; edits are written back on an explicit Save (see [`edit`]).
//! Colors follow the active Omarchy theme.

mod describe;
mod edit;
mod text_input;

use edit::Draft;
use encore::model::{Layout, WindowEntry};
use encore::{capture, restore, store};
use gpui::{
    div, prelude::*, px, rgb, size, AnyElement, App, Application, Bounds, ClickEvent, Context,
    ElementId, Entity, FocusHandle, Focusable, FontWeight, Rgba, SharedString, Subscription,
    TitlebarOptions, Window, WindowBounds, WindowOptions,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use text_input::{InputColors, InputEvent, TextInput};

#[derive(Clone, Copy)]
struct Theme {
    bg: Rgba,
    bg_dark: Rgba,
    bg_light: Rgba,
    fg: Rgba,
    fg_dim: Rgba,
    fg_bright: Rgba,
    accent: Rgba,
    muted: Rgba,
    selection: Rgba,
    green: Rgba,
    red: Rgba,
    yellow: Rgba,
}

fn hex(v: &str) -> Option<Rgba> {
    let h = v.trim_start_matches('#');
    if h.len() != 6 {
        return None;
    }
    u32::from_str_radix(h, 16).ok().map(rgb)
}

fn omarchy_theme_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join(".local/state/omarchy/current/theme")
}

impl Theme {
    /// Read the active Omarchy theme's colors.toml; fall back to Tokyo Night.
    fn load() -> Self {
        let table: toml::Table = std::fs::read_to_string(omarchy_theme_dir().join("colors.toml"))
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or_default();
        let get = |key: &str, fallback: u32| {
            table
                .get(key)
                .and_then(|v| v.as_str())
                .and_then(hex)
                .unwrap_or(rgb(fallback))
        };
        Self {
            bg: get("background", 0x1a1b26),
            bg_dark: get("dark_background", 0x13141c),
            bg_light: get("lighter_background", 0x24283b),
            fg: get("foreground", 0xa9b1d6),
            fg_dim: get("dark_foreground", 0x565f89),
            fg_bright: get("bright_foreground", 0xc0caf5),
            accent: get("accent", 0x7aa2f7),
            muted: get("muted", 0x414868),
            selection: get("selection", 0x292e42),
            green: get("green", 0x9ece6a),
            red: get("red", 0xf7768e),
            yellow: get("yellow", 0xe0af68),
        }
    }

    fn input_colors(&self) -> InputColors {
        InputColors {
            text: self.fg_bright,
            placeholder: self.fg_dim,
            cursor: self.accent,
            selection: self.selection,
        }
    }
}

/// The window whose launch command is being edited.
#[derive(Clone, PartialEq, Eq)]
struct EditingCommand {
    layout: String,
    index: usize,
}

struct Manager {
    theme: Theme,
    layouts: Vec<Layout>,
    selected: usize,
    status: SharedString,
    status_ok: bool,
    /// True while a restore runs; further Restore clicks are ignored.
    restoring: bool,
    /// Layouts with edits, by name. Kept across selection changes and
    /// Refresh until saved or discarded.
    drafts: HashMap<String, Draft>,
    /// The one text field, moved to whichever row is being edited.
    input: Entity<TextInput>,
    editing: Option<EditingCommand>,
    /// Set by a close request refused for unsaved edits; a second one
    /// closes.
    close_warned: bool,
    /// Rows showing their whole command, by layout name and window index.
    expanded: HashSet<(String, usize)>,
    focus: FocusHandle,
    _input_events: Subscription,
}

impl Manager {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let theme = Theme::load();
        let input = cx.new(|cx| TextInput::new(theme.input_colors(), cx));
        let sub = cx.subscribe_in(
            &input,
            window,
            |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::Submit => this.apply_command(window, cx),
                InputEvent::Cancel => this.cancel_edit(window, cx),
            },
        );
        let mut m = Self {
            theme,
            layouts: Vec::new(),
            selected: 0,
            status: "".into(),
            status_ok: true,
            restoring: false,
            drafts: HashMap::new(),
            input,
            editing: None,
            close_warned: false,
            expanded: HashSet::new(),
            focus: cx.focus_handle(),
            _input_events: sub,
        };
        m.load_layouts();
        m
    }

    fn load_layouts(&mut self) {
        match store::list() {
            Ok(layouts) => {
                self.layouts = layouts;
                self.selected = self.selected.min(self.layouts.len().saturating_sub(1));
                self.set_status(
                    format!(
                        "{} layout(s) in {}",
                        self.layouts.len(),
                        store::layouts_dir().display()
                    ),
                    true,
                );
                // A draft without edits holds nothing; dropped, so that the
                // next edit starts from the file as it is now.
                // Not the one whose command field is open, which Apply
                // writes into.
                let open = self.editing.as_ref().map(|e| e.layout.clone());
                self.drafts
                    .retain(|n, d| d.is_dirty() || open.as_ref() == Some(n));
                // Edits to a layout that is gone cannot be saved.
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
        self.drafts.values().any(Draft::is_dirty)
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
        // A new edit after a refused close: warn again on the next one.
        self.close_warned = false;
        Some(self.drafts.entry(name).or_insert_with(|| Draft::new(l)))
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.theme = Theme::load();
        let colors = self.theme.input_colors();
        self.input.update(cx, |i, cx| {
            i.colors = colors;
            cx.notify();
        });
        self.load_layouts();
        cx.notify();
    }

    fn select(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected != i {
            self.close_editor(window, cx);
        }
        self.selected = i;
        cx.notify();
    }

    fn save_snapshot(&mut self, cx: &mut Context<Self>) {
        let name = format!("saved-{}", chrono::Local::now().format("%Y%m%d-%H%M%S"));
        match capture::snapshot(&name).and_then(|l| store::save(&l)) {
            Ok(_) => {
                self.load_layouts();
                if let Some(i) = self.layouts.iter().position(|l| l.name == name) {
                    self.selected = i;
                }
                self.set_status(format!("saved `{name}`"), true);
            }
            Err(e) => self.set_status(format!("save failed: {e:#}"), false),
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

    fn start_edit_command(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = self.draft_mut() else {
            return;
        };
        let Some(w) = d.edited.windows.get(i) else {
            return;
        };
        // Start from the override, or else from the command restore runs
        // now; confirming that unchanged sets no override.
        let text = w
            .launch
            .command
            .clone()
            .or_else(|| edit::recorded_command(w))
            .unwrap_or_default();
        let layout = d.edited.name.clone();
        self.editing = Some(EditingCommand { layout, index: i });
        self.input.update(cx, |input, cx| {
            input.set(text, "shell command (empty: no override)", cx)
        });
        window.focus(&self.input.focus_handle(cx));
        cx.notify();
    }

    fn apply_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(e) = self.editing.clone() else {
            return;
        };
        let text = self.input.read(cx).text().to_string();
        if let Some(d) = self.drafts.get_mut(&e.layout) {
            d.set_command(e.index, &text);
        }
        self.close_editor(window, cx);
    }

    fn clear_command(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(e) = self.editing.clone() {
            if let Some(d) = self.drafts.get_mut(&e.layout) {
                d.set_command(e.index, "");
            }
        }
        self.close_editor(window, cx);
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

    /// Save the selected auto layout under a new name that can be edited.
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
                if let Some(i) = self.layouts.iter().position(|l| l.name == name) {
                    self.selected = i;
                }
                self.set_status(format!("kept a copy as `{name}`; it can be edited"), true);
            }
            Err(e) => self.set_status(format!("could not keep a copy: {e:#}"), false),
        }
        cx.notify();
    }

    /// Whether the window may close: not with unsaved edits, unless asked
    /// twice.
    fn may_close(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.any_dirty() || self.close_warned {
            return true;
        }
        self.close_warned = true;
        let names: Vec<&str> = self
            .drafts
            .iter()
            .filter(|(_, d)| d.is_dirty())
            .map(|(n, _)| n.as_str())
            .collect();
        self.set_status(
            format!(
                "unsaved edits to {}; close again to discard them",
                names.join(", ")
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
        self.restoring = true;
        self.set_status(format!("restoring `{}`…", layout.name), true);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let name = layout.name.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    // A panic must not leave the button stuck in the busy state.
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        restore::restore(&layout, &restore::Options::default())
                    }))
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("restore panicked")))
                })
                .await;
            this.update(cx, |this, cx| {
                this.restoring = false;
                match result {
                    Ok(report) => {
                        let mut text = format!(
                            "launched {} window(s) from `{name}`, skipped {}",
                            report.launched.len(),
                            report.skipped.len()
                        );
                        if !report.moved.is_empty() {
                            text.push_str(&format!(", moved {}", report.moved.len()));
                        }
                        if !report.failed.is_empty() {
                            text.push_str(&format!(", failed {}", report.failed.len()));
                        }
                        this.set_status(text, report.failed.is_empty())
                    }
                    Err(e) => this.set_status(format!("restore failed: {e:#}"), false),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        div()
            .w(px(280.))
            .flex_shrink_0()
            .flex()
            .flex_col()
            .bg(t.bg_dark)
            .border_r_1()
            .border_color(t.muted)
            .child(
                div()
                    .px_4()
                    .py_3()
                    .text_color(t.fg_bright)
                    .font_weight(FontWeight::BOLD)
                    .child("Layouts"),
            )
            .child(
                div()
                    .id("layout-list")
                    .flex_1()
                    .overflow_y_scroll()
                    .children(self.layouts.iter().enumerate().map(|(i, l)| {
                        let selected = i == self.selected;
                        let dirty = self.dirty(&l.name);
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
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .text_color(if selected { t.fg_bright } else { t.fg })
                                            .child(l.name.clone()),
                                    )
                                    .when(dirty, |d| {
                                        d.child(
                                            div()
                                                .flex_shrink_0()
                                                .text_xs()
                                                .text_color(t.yellow)
                                                .child("● unsaved"),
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
                    })),
            )
    }

    fn detail(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme;
        let Some(layout) = self.current() else {
            return div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .justify_center()
                .text_color(t.fg_dim)
                .child(
                    "No layouts yet. Use “Save current” below, or run `encore save` in a terminal.",
                )
                .into_any_element();
        };
        let auto = edit::auto_layout(&layout.name);
        let draft = self.current_draft();

        let mut by_workspace: BTreeMap<i32, Vec<(usize, &WindowEntry)>> = BTreeMap::new();
        for (i, w) in layout.windows.iter().enumerate() {
            by_workspace.entry(w.workspace_id).or_default().push((i, w));
        }
        let monitors = layout
            .monitors
            .iter()
            .map(|m| format!("{} {}×{}", m.name, m.width, m.height))
            .collect::<Vec<_>>()
            .join(", ");
        let saved = layout
            .saved_at
            .with_timezone(&chrono::Local)
            .format("%A %b %-d, %Y at %H:%M");

        div()
            .id("detail")
            .flex_1()
            // Without this the pane's automatic minimum width is the min-content
            // width of its rows, i.e. the full untruncated command lines.
            .min_w_0()
            .overflow_y_scroll()
            .p_4()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .truncate()
                            .text_lg()
                            .text_color(t.fg_bright)
                            .font_weight(FontWeight::BOLD)
                            .child(layout.name.clone()),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .text_color(t.fg_dim)
                            .child(format!("Saved {saved}")),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .text_color(t.fg_dim)
                            .child(format!("Monitors: {monitors}")),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(t.fg_dim)
                            .child("Restore launches only the windows below that are not already open; under each, how it comes back (click a command to see all of it)."),
                    ),
            )
            .when_some(auto, |d, why| {
                d.child(
                    div()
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
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(t.accent)
                            .child(format!("WORKSPACE {ws}")),
                    )
                    .children(windows.into_iter().map(|(i, w)| {
                        let changed = draft.is_some_and(|d| d.window_changed(i));
                        self.window_row(i, w, auto.is_none(), changed, cx)
                    }))
            }))
            .into_any_element()
    }

    fn window_row(
        &self,
        i: usize,
        w: &WindowEntry,
        editable: bool,
        changed: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = self.theme;
        let how = describe::how(w);
        let command = describe::command(w);
        let name = self.selected_name().unwrap_or_default();
        let editing = self
            .editing
            .as_ref()
            .is_some_and(|e| e.index == i && e.layout == name);
        let expanded = self.expanded.contains(&(name, i));
        let mut badges: Vec<&'static str> = Vec::new();
        if w.floating {
            badges.push("float");
        }
        if w.pinned {
            badges.push("pin");
        }
        if w.fullscreen > 0 {
            badges.push("fullscreen");
        }
        div()
            .flex()
            .flex_col()
            .gap_1()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(t.bg_light)
            .border_l_2()
            .border_color(if changed { t.yellow } else { t.bg_light })
            .when(w.disabled, |d| d.opacity(0.6))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .items_baseline()
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(t.fg_bright)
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
                    .children(badges.into_iter().map(|b| {
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .px_1()
                            .rounded_sm()
                            .bg(t.muted)
                            .text_color(t.fg_bright)
                            .child(b)
                    }))
                    .when(editable, |d| {
                        d.child(small_button(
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
                    }),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(if how.method.launched() {
                        t.fg
                    } else {
                        t.yellow
                    })
                    .child(how.text),
            )
            .when(!editing, |d| {
                // Click to show the whole command, wrapped.
                d.child(
                    div()
                        .id(ElementId::NamedInteger("command".into(), i as u64))
                        .text_xs()
                        .text_color(t.fg_dim)
                        .cursor_pointer()
                        .when(!expanded, |d| d.truncate())
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_expanded(i, cx)))
                        .child(command),
                )
            })
            .when(editing, |d| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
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
                                .child(self.input.clone()),
                        )
                        .child(small_button(
                            "apply-command",
                            "Apply",
                            t,
                            cx.listener(|this, _, window, cx| this.apply_command(window, cx)),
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
        let dirty = name.as_deref().is_some_and(|n| self.dirty(n));
        let changed = self.current_draft().map_or(0, Draft::changed_windows);
        div()
            .flex()
            .items_center()
            .gap_2()
            .px_4()
            .py_2()
            .bg(t.bg_dark)
            .border_t_1()
            .border_color(t.muted)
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
                "Save current",
                t,
                false,
                false,
                cx.listener(|this, _, _, cx| this.save_snapshot(cx)),
            ))
            .child(button(
                "restore",
                if self.restoring {
                    "Restoring…"
                } else {
                    "Restore"
                },
                t,
                true,
                self.restoring || dirty,
                cx.listener(|this, _, _, cx| this.restore_selected(cx)),
            ))
            .when(dirty, |d| {
                d.child(div().w(px(12.)))
                    .child(
                        div()
                            .text_xs()
                            .text_color(t.yellow)
                            .child(format!("{changed} window(s) edited")),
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
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(if self.status_ok { t.fg_dim } else { t.red })
                    .child(self.status.clone()),
            )
    }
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
            .track_focus(&self.focus)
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
        let bounds = Bounds::centered(None, size(px(1000.), px(680.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                // Only the X11 backend reads this; see set_window_title below.
                titlebar: Some(TitlebarOptions {
                    title: Some("Encore".into()),
                    ..Default::default()
                }),
                app_id: Some("encore-ui".into()),
                window_min_size: Some(size(px(640.), px(400.))),
                ..Default::default()
            },
            |window, cx| {
                // gpui 0.2.2's Wayland backend ignores `titlebar.title` when it
                // creates the xdg_toplevel (only `app_id` is applied), so the
                // title has to be set on the window explicitly.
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
