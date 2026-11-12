//! Encore layout manager: a GPUI window that lists saved layouts, shows the
//! windows each one would restore, and can save or restore from the footer.
//! Colors follow the active Omarchy theme.

use encore::model::{Layout, WindowEntry};
use encore::{capture, restore, store};
use gpui::{
    div, prelude::*, px, rgb, size, AnyElement, App, Application, Bounds, ClickEvent, Context,
    ElementId, FontWeight, Rgba, SharedString, TitlebarOptions, Window, WindowBounds,
    WindowOptions,
};
use std::collections::BTreeMap;
use std::path::PathBuf;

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
        }
    }
}

struct Manager {
    theme: Theme,
    layouts: Vec<Layout>,
    selected: usize,
    status: SharedString,
    status_ok: bool,
    /// True while a restore runs; further Restore clicks are ignored.
    restoring: bool,
}

impl Manager {
    fn new() -> Self {
        let mut m = Self {
            theme: Theme::load(),
            layouts: Vec::new(),
            selected: 0,
            status: "".into(),
            status_ok: true,
            restoring: false,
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
            }
            Err(e) => self.set_status(format!("could not list layouts: {e:#}"), false),
        }
    }

    fn set_status(&mut self, text: impl Into<SharedString>, ok: bool) {
        self.status = text.into();
        self.status_ok = ok;
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.theme = Theme::load();
        self.load_layouts();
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

    fn restore_selected(&mut self, cx: &mut Context<Self>) {
        if self.restoring {
            return;
        }
        let Some(layout) = self.layouts.get(self.selected).cloned() else {
            return;
        };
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
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.selected = i;
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .truncate()
                                    .text_color(if selected { t.fg_bright } else { t.fg })
                                    .child(l.name.clone()),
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

    fn detail(&self) -> AnyElement {
        let t = self.theme;
        let Some(layout) = self.layouts.get(self.selected) else {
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

        let mut by_workspace: BTreeMap<i32, Vec<&WindowEntry>> = BTreeMap::new();
        for w in &layout.windows {
            by_workspace.entry(w.workspace_id).or_default().push(w);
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
                    ),
            )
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
                    .children(windows.into_iter().map(|w| window_row(t, w)))
            }))
            .into_any_element()
    }

    fn footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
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
                self.restoring,
                cx.listener(|this, _, _, cx| this.restore_selected(cx)),
            ))
            .child(div().flex_1())
            .child(
                div()
                    .text_xs()
                    .text_color(if self.status_ok { t.fg_dim } else { t.red })
                    .child(self.status.clone()),
            )
    }
}

fn window_row(t: Theme, w: &WindowEntry) -> impl IntoElement {
    let command = w
        .launch
        .shell_command()
        .unwrap_or_else(|| "(no launch command recorded)".into());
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
    if w.secondary {
        badges.push("shared process");
    }
    if w.disabled {
        badges.push("disabled");
    }
    div()
        .flex()
        .flex_col()
        .gap_1()
        .px_3()
        .py_2()
        .rounded_md()
        .bg(t.bg_light)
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
                })),
        )
        .child(
            div()
                .text_xs()
                .text_color(t.fg_dim)
                .truncate()
                .child(command),
        )
}

fn button(
    id: &'static str,
    label: &'static str,
    t: Theme,
    primary: bool,
    busy: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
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

impl Render for Manager {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = self.theme;
        div()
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
                    .child(self.detail()),
            )
            .child(self.footer(cx))
    }
}

fn main() {
    Application::new().run(|cx: &mut App| {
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
                cx.new(|_| Manager::new())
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
