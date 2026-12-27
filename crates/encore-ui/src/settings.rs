//! 4-tab Settings workspace for `encore-ui`:
//! - **Health & Updates**: live `encore doctor` diagnostics, 1-click fixes,
//!   cached/on-demand GitHub Release update check, and `✦ Ask Agent`.
//! - **Behavior**: tactile switch tracks grouped by domain with "when it runs"
//!   badges so every setting is immediately predictable.
//! - **Apps & Safety**: live desktop app Capture/Ignore checklist (with real
//!   XDG app icons) + custom wildcard rules + `prepare-exit` Exit Safety list.
//! - **Advanced**: terminal classes, optional foreground relaunch, extra env
//!   vars, built-in multi-window reference, and a live `config.toml` preview.

use super::*;
use encore::doctor::Severity;

/// Tactile high-contrast sliding switch pill (`42×22px`) rendered inside a
/// clickable setting card so clicking anywhere on the card or switch toggles it.
fn switch_pill(on: bool, t: Theme) -> impl IntoElement {
    div()
        .flex_shrink_0()
        .w(px(42.))
        .h(px(22.))
        .p(px(2.))
        .rounded_full()
        .bg(if on { t.accent } else { t.bg_dark })
        .border_1()
        .border_color(if on { t.accent } else { t.tint(t.fg, 0.25) })
        .flex()
        .items_center()
        .when(on, |d| d.justify_end())
        .when(!on, |d| d.justify_start())
        .child(
            div()
                .w(px(16.))
                .h(px(16.))
                .rounded_full()
                .bg(if on { t.bg_dark } else { t.fg_dim }),
        )
}

impl Manager {
    pub(super) fn render_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme;
        let cfg_path = encore::config::config_path();

        let health_issues = self.doctor_report.as_ref().map_or(0, |r| {
            r.checks
                .iter()
                .filter(|c| matches!(c.status, Severity::Warn | Severity::Fail))
                .count()
        });
        let has_update = self
            .update_info
            .as_ref()
            .is_some_and(|u| u.update_available);

        let tab_btn = |tab: SettingsTab,
                       id: &'static str,
                       icon: &'static str,
                       label: &'static str,
                       badge: Option<(String, Rgba)>,
                       cx: &mut Context<Self>| {
            let active = self.settings_tab == tab;
            div()
                .id(id)
                .flex_1()
                .min_w_0()
                .px_2()
                .py_2()
                .rounded_md()
                .cursor_pointer()
                .flex()
                .items_center()
                .justify_center()
                .gap(px(6.))
                .bg(if active {
                    t.tint(t.accent, 0.20)
                } else {
                    t.bg_dark
                })
                .border_1()
                .border_color(if active { t.accent } else { t.hairline() })
                .text_xs()
                .font_weight(if active {
                    FontWeight::BOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(if active { t.fg_bright } else { t.fg })
                .hover(move |s| s.border_color(t.accent))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.close_editor(window, cx);
                    this.settings_tab = tab;
                    if tab == SettingsTab::Health && this.doctor_report.is_none() {
                        this.refresh_diagnostics(cx);
                    }
                    cx.notify();
                }))
                .child(div().flex_shrink_0().child(icon))
                .child(div().truncate().text_ellipsis().child(label))
                .when_some(badge, |d, (text, color)| {
                    d.child(tinted_pill(text, color, t))
                })
        };

        let health_badge = if has_update {
            Some(("update".into(), t.accent))
        } else if health_issues > 0 {
            Some((format!("{health_issues}"), t.yellow))
        } else if self.doctor_report.is_some() {
            Some(("✓".into(), t.green))
        } else {
            None
        };

        let tab_body = match self.settings_tab {
            SettingsTab::Health => self.settings_tab_health(cx),
            SettingsTab::Behavior => self.settings_tab_behavior(cx),
            SettingsTab::Apps => self.settings_tab_apps(cx),
            SettingsTab::Advanced => self.settings_tab_advanced(cx),
        };

        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            // Pinned Settings Header + 4-tab bar (never scrolls or jumps across tabs)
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
                    .gap_3()
                    // Top Header: Title + Path + Ask Agent / Discard / Reset / Save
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
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .whitespace_nowrap()
                                            .text_size(px(22.))
                                            .text_color(t.fg_bright)
                                            .font_weight(FontWeight::BOLD)
                                            .child("Settings"),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .min_w_0()
                                            .truncate()
                                            .text_ellipsis()
                                            .font_family("monospace")
                                            .text_xs()
                                            .text_color(t.fg_dim)
                                            .child(shorten_home(&cfg_path.display().to_string())),
                                    ),
                            )
                            .child(
                                div()
                                    .id("settings-ask-agent")
                                    .flex_shrink_0()
                                    .px_3()
                                    .py_1()
                                    .rounded_md()
                                    .cursor_pointer()
                                    .bg(t.tint(t.accent, 0.16))
                                    .border_1()
                                    .border_color(t.tint(t.accent, 0.45))
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(t.accent)
                                    .hover(move |s| s.bg(t.accent).text_color(t.bg))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.launch_agent_helper(None, cx)
                                    }))
                                    .child("✦ Ask Agent"),
                            )
                            .when(self.config_dirty, |d| {
                                d.child(button(
                                    "cfg-discard",
                                    "Discard",
                                    t,
                                    false,
                                    false,
                                    cx.listener(|this, _, _, cx| this.discard_config_changes(cx)),
                                ))
                            })
                            .child(button(
                                "cfg-reset",
                                "Defaults",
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
                    // Unsaved / Error banners
                    .when(self.config_dirty, |d| {
                        d.child(
                            div()
                                .px_3()
                                .py_2()
                                .rounded_md()
                                .bg(t.tint(t.yellow, 0.12))
                                .border_1()
                                .border_color(t.tint(t.yellow, 0.45))
                                .text_xs()
                                .text_color(t.fg_bright)
                                .child("● Unsaved changes — click Save settings above to write config.toml. Changes apply automatically on the next save, restore, or monitor reflow."),
                        )
                    })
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
                    // 4-tab Segmented Bar (fixed width, zero flex-wrap compression)
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(tab_btn(
                                SettingsTab::Health,
                                "tab-health",
                                "󰓙",
                                "Health & Updates",
                                health_badge,
                                cx,
                            ))
                            .child(tab_btn(
                                SettingsTab::Behavior,
                                "tab-behavior",
                                "⚡",
                                "Behavior",
                                None,
                                cx,
                            ))
                            .child(tab_btn(
                                SettingsTab::Apps,
                                "tab-apps",
                                "󰣆",
                                "Apps & Safety",
                                None,
                                cx,
                            ))
                            .child(tab_btn(
                                SettingsTab::Advanced,
                                "tab-advanced",
                                "⚙",
                                "Advanced",
                                None,
                                cx,
                            )),
                    ),
            )
            // Scrollable tab body below pinned header & tabs
            .child(
                div()
                    .id("settings-detail")
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .px(px(metrics::PAGE_PADDING))
                            .py(px(16.))
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(tab_body),
                    ),
            )
            .into_any_element()
    }

    /// Tab 1: Live `encore doctor` health checks + Version/Update card.
    fn settings_tab_health(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme;
        let current_ver = env!("CARGO_PKG_VERSION");

        let update_card = {
            let upd = self.update_info.as_ref();
            let avail = upd.is_some_and(|u| u.update_available);
            let latest = upd.and_then(|u| u.latest.as_deref());
            let err = upd.and_then(|u| u.error.as_deref());
            let status_text = if self.update_checking {
                "Checking GitHub Releases…".to_string()
            } else if let Some(e) = err {
                format!("Check failed: {e}")
            } else if avail {
                format!("Update v{} is available!", latest.unwrap_or("?"))
            } else if let Some(l) = latest {
                format!("Up to date (latest release: v{l})")
            } else {
                "Not checked yet (cached for 6 hours)".to_string()
            };

            div()
                .w_full()
                .p_3()
                .rounded_md()
                .bg(if avail {
                    t.tint(t.accent, 0.12)
                } else {
                    t.bg_light
                })
                .border_1()
                .border_color(if avail {
                    t.tint(t.accent, 0.50)
                } else {
                    t.hairline()
                })
                .flex()
                .items_center()
                .gap_3()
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
                                .gap_2()
                                .child(
                                    div()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(t.fg_bright)
                                        .child(format!("Encore v{current_ver}")),
                                )
                                .child(tinted_pill(
                                    if avail {
                                        "Update available"
                                    } else {
                                        "Installed"
                                    },
                                    if avail { t.accent } else { t.green },
                                    t,
                                )),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(if err.is_some() { t.yellow } else { t.fg_dim })
                                .child(status_text),
                        ),
                )
                .child(small_button(
                    "check-update-btn",
                    if self.update_checking {
                        "Checking…"
                    } else {
                        "Check for updates"
                    },
                    t,
                    cx.listener(|this, _, _, cx| this.check_updates_async(true, cx)),
                ))
                .when(avail, |d| {
                    d.child(button(
                        "install-update-btn",
                        "Install update",
                        t,
                        true,
                        false,
                        cx.listener(|this, _, _, cx| this.run_self_update_terminal(cx)),
                    ))
                })
        };

        let doctor_card = {
            let (summary_text, summary_col, health_issues) = match &self.doctor_report {
                None => ("Running diagnostics…".to_string(), t.fg_dim, 0usize),
                Some(rep) => {
                    let fails = rep
                        .checks
                        .iter()
                        .filter(|c| c.status == Severity::Fail)
                        .count();
                    let warns = rep
                        .checks
                        .iter()
                        .filter(|c| c.status == Severity::Warn)
                        .count();
                    if fails > 0 {
                        (
                            format!("{fails} failed · {warns} warning(s)"),
                            t.red,
                            fails + warns,
                        )
                    } else if warns > 0 {
                        (format!("{warns} warning(s)"), t.yellow, warns)
                    } else {
                        (
                            format!("All {} checks passing", rep.checks.len()),
                            t.green,
                            0,
                        )
                    }
                }
            };

            div()
                .w_full()
                .p_3()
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
                        .pb_1()
                        .child(
                            div()
                                .font_weight(FontWeight::BOLD)
                                .text_color(t.fg_bright)
                                .child("System Health"),
                        )
                        .child(tinted_pill(summary_text, summary_col, t))
                        .child(div().flex_1())
                        .when(health_issues > 0, |d| {
                            d.child(button(
                                "doctor-fix-all",
                                if self.doctor_loading {
                                    "Fixing…"
                                } else {
                                    "Fix issues"
                                },
                                t,
                                true,
                                self.doctor_loading,
                                cx.listener(|this, _, _, cx| this.run_doctor_fix(cx)),
                            ))
                        })
                        .child(small_button(
                            "doctor-restart-watcher",
                            "Restart watcher",
                            t,
                            cx.listener(|this, _, _, cx| this.restart_watcher_service(cx)),
                        ))
                        .child(small_button(
                            "doctor-rerun",
                            if self.doctor_loading {
                                "Checking…"
                            } else {
                                "Re-run checks"
                            },
                            t,
                            cx.listener(|this, _, _, cx| this.refresh_diagnostics(cx)),
                        )),
                )
                .when_some(self.doctor_report.as_ref(), |d, rep| {
                    d.children(rep.checks.iter().map(|c| {
                        let col = match c.status {
                            Severity::Ok => t.green,
                            Severity::Warn => t.yellow,
                            Severity::Fail => t.red,
                            Severity::Info => t.accent,
                        };
                        div()
                            .w_full()
                            .px_2()
                            .py(px(6.))
                            .rounded_sm()
                            .bg(t.bg_dark)
                            .border_1()
                            .border_color(if matches!(c.status, Severity::Warn | Severity::Fail) {
                                t.tint(col, 0.45)
                            } else {
                                t.hairline()
                            })
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .w(px(16.))
                                            .text_center()
                                            .text_xs()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(col)
                                            .child(c.status.symbol()),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(t.fg_bright)
                                            .child(c.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_xs()
                                            .text_color(t.fg_dim)
                                            .child(shorten_home(&c.detail)),
                                    ),
                            )
                            .when_some(c.hint.as_ref(), |d, hint| {
                                d.child(
                                    div()
                                        .pl(px(24.))
                                        .text_xs()
                                        .text_color(col)
                                        .child(format!("→ {}", shorten_home(hint))),
                                )
                            })
                    }))
                })
        };

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(update_card)
            .child(doctor_card)
            .into_any_element()
    }

    /// Tab 2: Compact 2-column bento grid of high-contrast toggle cards that
    /// fits cleanly above the fold without vertical scrolling.
    fn settings_tab_behavior(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme;
        let cfg = &self.config;

        let bento_card = |id: &'static str,
                          title: &'static str,
                          when_badge: &'static str,
                          desc: &'static str,
                          on: bool,
                          on_click: Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>| {
            div()
                .id(id)
                .flex_1()
                .min_w_0()
                .p_3()
                .rounded_lg()
                .cursor_pointer()
                .bg(if on {
                    t.tint(t.accent, 0.08)
                } else {
                    t.bg_light
                })
                .border_1()
                .border_color(if on {
                    t.tint(t.accent, 0.32)
                } else {
                    t.hairline()
                })
                .hover(move |s| s.border_color(t.accent))
                .on_click(move |ev, w, cx| on_click(ev, w, cx))
                .flex()
                .flex_col()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .child(
                                    div()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(t.fg_bright)
                                        .child(title),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .child(tinted_pill(when_badge, t.accent, t)),
                                ),
                        )
                        .child(switch_pill(on, t)),
                )
                .child(div().text_xs().text_color(t.fg_dim).child(desc))
        };

        let bento_row = |left: gpui::Stateful<gpui::Div>, right: gpui::Stateful<gpui::Div>| {
            div()
                .w_full()
                .min_w_0()
                .flex()
                .gap_3()
                .child(left)
                .child(right)
        };

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(bento_row(
                bento_card(
                    "card-monitor-profiles",
                    "Monitor profiles & wake reflow",
                    "on dock & wake",
                    "Maintains profile-<monitors> layouts and reflows windows back to their displays on dock, undock, or wake.",
                    cfg.auto_monitor_profiles,
                    Box::new(cx.listener(|this, _, _, cx| {
                        this.config.auto_monitor_profiles = !this.config.auto_monitor_profiles;
                        this.config_dirty = true;
                        this.close_warned = false;
                        cx.notify();
                    })),
                ),
                bento_card(
                    "card-preserve-dwindle",
                    "Preserve dwindle splits",
                    "on mode switch",
                    "Keeps exact split trees and ratios when cycling through scrolling, master, monocle, or floating mode.",
                    cfg.preserve_dwindle_across_modes,
                    Box::new(cx.listener(|this, _, _, cx| {
                        this.config.preserve_dwindle_across_modes =
                            !this.config.preserve_dwindle_across_modes;
                        this.config_dirty = true;
                        this.close_warned = false;
                        cx.notify();
                    })),
                ),
            ))
            .child(bento_row(
                bento_card(
                    "card-special-ws",
                    "Scratchpad workspaces",
                    "on save & restore",
                    "Includes Hyprland special:* scratchpad windows alongside regular numbered workspaces.",
                    cfg.capture_special_workspaces,
                    Box::new(cx.listener(|this, _, _, cx| {
                        this.config.capture_special_workspaces =
                            !this.config.capture_special_workspaces;
                        this.config_dirty = true;
                        this.close_warned = false;
                        cx.notify();
                    })),
                ),
                bento_card(
                    "card-herdr",
                    "Herdr pane resume",
                    "on reboot & exit",
                    "Captures local agy, claude, codex, and mux panes by exact session ID, parks on exit, and resumes after boot.",
                    cfg.restore_herdr_sessions,
                    Box::new(cx.listener(|this, _, _, cx| {
                        this.config.restore_herdr_sessions = !this.config.restore_herdr_sessions;
                        this.config_dirty = true;
                        this.close_warned = false;
                        cx.notify();
                    })),
                ),
            ))
            .child(bento_row(
                bento_card(
                    "card-clean-exit",
                    "Clean browser restore",
                    "on restore",
                    "Marks Chromium profiles cleanly exited before launch to suppress the 'Restore pages?' prompt.",
                    cfg.mark_browser_clean_exit,
                    Box::new(cx.listener(|this, _, _, cx| {
                        this.config.mark_browser_clean_exit = !this.config.mark_browser_clean_exit;
                        this.config_dirty = true;
                        this.close_warned = false;
                        cx.notify();
                    })),
                ),
                bento_card(
                    "card-mux",
                    "Terminal multiplexers",
                    "on restore",
                    "Auto-reattaches tmux and zellij sessions inside Ghostty, Foot, Kitty, and Alacritty windows.",
                    cfg.reattach_multiplexers,
                    Box::new(cx.listener(|this, _, _, cx| {
                        this.config.reattach_multiplexers = !this.config.reattach_multiplexers;
                        this.config_dirty = true;
                        this.close_warned = false;
                        cx.notify();
                    })),
                ),
            ))
            .into_any_element()
    }

    /// Tab 3: Live Desktop Apps Capture/Ignore checklist + custom patterns + Exit Safety.
    fn settings_tab_apps(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme;
        let cfg = &self.config;

        // Deduplicated live desktop apps (excluding encore-ui itself) so the
        // user can toggle Capture / Ignore with one click.
        let mut live_apps: Vec<(String, String, icons::ResolvedApp)> = Vec::new();
        let mut seen = HashSet::new();
        for c in &self.live_clients {
            if c.class.is_empty() || c.class == "encore-ui" || !seen.insert(c.class.clone()) {
                continue;
            }
            let synth = WindowEntry {
                class: c.class.clone(),
                initial_class: c.initial_class.clone(),
                title: c.title.clone(),
                ..Default::default()
            };
            let resolved = self.icon_catalog.resolve_window(&synth);
            let friendly = resolved.short_label(&synth);
            live_apps.push((c.class.clone(), friendly, resolved));
        }
        live_apps.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()));

        let adding_cls = self.editing == Some(Editing::ConfigAdd(ConfigList::IgnoreClasses));
        let adding_title = self.editing == Some(Editing::ConfigAdd(ConfigList::IgnoreTitles));
        let adding_sig = self.editing == Some(Editing::ConfigAdd(ConfigList::NeverSignal));

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3()
            // Card A: Live open apps checklist
            .child(
                div()
                    .w_full()
                    .p_3()
                    .rounded_md()
                    .bg(t.bg_light)
                    .border_1()
                    .border_color(t.hairline())
                    .flex()
                    .flex_col()
                    .gap_2()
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
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(t.fg_bright)
                                            .child("Open Desktop Apps — Capture vs Ignore"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(t.fg_dim)
                                            .child("Click any currently open app to toggle whether Encore saves it in layouts."),
                                    ),
                            )
                            .child(small_button(
                                "add-ignore-class-btn",
                                "+ Pattern",
                                t,
                                cx.listener(|this, _, window, cx| {
                                    this.start_config_add(ConfigList::IgnoreClasses, window, cx)
                                }),
                            )),
                    )
                    .when(adding_cls, |d| {
                        d.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(input_box(t, self.input.clone()))
                                .child(small_button(
                                    "ign-cls-apply",
                                    "Add",
                                    t,
                                    cx.listener(|this, _, window, cx| this.submit_input(window, cx)),
                                ))
                                .child(small_button(
                                    "ign-cls-cancel",
                                    "Cancel",
                                    t,
                                    cx.listener(|this, _, window, cx| this.cancel_edit(window, cx)),
                                )),
                        )
                    })
                    .when(live_apps.is_empty(), |d| {
                        d.child(
                            div()
                                .text_xs()
                                .text_color(t.fg_dim)
                                .child("No open desktop apps detected."),
                        )
                    })
                    .children(live_apps.into_iter().enumerate().map(
                        |(idx, (cls, friendly, resolved))| {
                            let ignored = cfg.is_ignored(&cls);
                            let exact_in_list = cfg.ignore_classes.iter().any(|c| c == &cls);
                            let cls_click = cls.clone();
                            div()
                                .id(ElementId::NamedInteger("live-app-toggle".into(), idx as u64))
                                .w_full()
                                .px_2()
                                .py(px(6.))
                                .rounded_sm()
                                .bg(t.bg_dark)
                                .border_1()
                                .border_color(if ignored {
                                    t.tint(t.red, 0.35)
                                } else {
                                    t.hairline()
                                })
                                .cursor_pointer()
                                .hover(move |s| s.border_color(t.accent))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_ignore_class(cls_click.clone(), cx)
                                }))
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(render_app_icon(&resolved, 18.0, 15.0, t))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(if ignored {
                                                    t.fg_dim
                                                } else {
                                                    t.fg_bright
                                                })
                                                .child(friendly),
                                        )
                                        .child(
                                            div()
                                                .min_w_0()
                                                .truncate()
                                                .text_ellipsis()
                                                .font_family("monospace")
                                                .text_xs()
                                                .text_color(t.fg_dim)
                                                .child(cls),
                                        ),
                                )
                                .child(tinted_pill(
                                    if ignored {
                                        if exact_in_list {
                                            "✕ Ignored"
                                        } else {
                                            "✕ Ignored (glob)"
                                        }
                                    } else {
                                        "✓ Captured"
                                    },
                                    if ignored { t.red } else { t.green },
                                    t,
                                ))
                        },
                    ))
                    // Active ignore class patterns summary
                    .child(
                        div()
                            .pt_1()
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
                                    .child("IGNORED PATTERNS:"),
                            )
                            .children(cfg.ignore_classes.iter().enumerate().map(|(idx, val)| {
                                div()
                                    .id(ElementId::NamedInteger("ign-cls-chip".into(), idx as u64))
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .px_2()
                                    .py(px(2.))
                                    .rounded_sm()
                                    .bg(t.tint(t.red, 0.12))
                                    .border_1()
                                    .border_color(t.tint(t.red, 0.35))
                                    .text_xs()
                                    .text_color(t.fg_bright)
                                    .cursor_pointer()
                                    .hover(move |s| s.border_color(t.red))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.remove_config_list_item(
                                            ConfigList::IgnoreClasses,
                                            idx,
                                            cx,
                                        )
                                    }))
                                    .child(val.clone())
                                    .child(div().text_color(t.fg_dim).child("×"))
                            })),
                    )
                    // Ignored title patterns (compact row)
                    .child(
                        div()
                            .pt_1()
                            .border_t_1()
                            .border_color(t.hairline())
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
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(t.fg)
                                            .child("Ignored window titles (e.g. Picture-in-Picture, Save As)"),
                                    )
                                    .child(small_button(
                                        "add-ignore-title-btn",
                                        "+ Title",
                                        t,
                                        cx.listener(|this, _, window, cx| {
                                            this.start_config_add(
                                                ConfigList::IgnoreTitles,
                                                window,
                                                cx,
                                            )
                                        }),
                                    )),
                            )
                            .when(adding_title, |d| {
                                d.child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(input_box(t, self.input.clone()))
                                        .child(small_button(
                                            "ign-title-apply",
                                            "Add",
                                            t,
                                            cx.listener(|this, _, window, cx| {
                                                this.submit_input(window, cx)
                                            }),
                                        ))
                                        .child(small_button(
                                            "ign-title-cancel",
                                            "Cancel",
                                            t,
                                            cx.listener(|this, _, window, cx| {
                                                this.cancel_edit(window, cx)
                                            }),
                                        )),
                                )
                            })
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap_1()
                                    .when(cfg.ignore_titles.is_empty(), |d| {
                                        d.child(
                                            div()
                                                .text_xs()
                                                .text_color(t.fg_dim)
                                                .child("None configured"),
                                        )
                                    })
                                    .children(cfg.ignore_titles.iter().enumerate().map(
                                        |(idx, val)| {
                                            div()
                                                .id(ElementId::NamedInteger(
                                                    "ign-title-chip".into(),
                                                    idx as u64,
                                                ))
                                                .flex()
                                                .items_center()
                                                .gap_1()
                                                .px_2()
                                                .py(px(2.))
                                                .rounded_sm()
                                                .bg(t.bg_dark)
                                                .border_1()
                                                .border_color(t.hairline())
                                                .text_xs()
                                                .text_color(t.fg_bright)
                                                .cursor_pointer()
                                                .hover(move |s| s.border_color(t.red))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.remove_config_list_item(
                                                        ConfigList::IgnoreTitles,
                                                        idx,
                                                        cx,
                                                    )
                                                }))
                                                .child(val.clone())
                                                .child(div().text_color(t.fg_dim).child("×"))
                                        },
                                    )),
                            ),
                    ),
            )
            // Card B: Pre-exit Busy Guard (`warn_before_exit`)
            .child(
                div()
                    .id("card-warn-before-exit")
                    .w_full()
                    .min_w_0()
                    .p_3()
                    .rounded_md()
                    .cursor_pointer()
                    .bg(if cfg.warn_before_exit {
                        t.tint(t.accent, 0.08)
                    } else {
                        t.bg_light
                    })
                    .border_1()
                    .border_color(if cfg.warn_before_exit {
                        t.tint(t.accent, 0.32)
                    } else {
                        t.hairline()
                    })
                    .hover(move |s| s.border_color(t.accent))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.config.warn_before_exit = !this.config.warn_before_exit;
                        this.config_dirty = true;
                        this.close_warned = false;
                        cx.notify();
                    }))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(t.fg_bright)
                                            .child("Warn before exit when busy"),
                                    )
                                    .child(tinted_pill("on logout & reboot", t.accent, t)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(t.fg_dim)
                                    .child("Prompts before logout, reboot, or shutdown if a local coding agent is mid-turn or a migration, build, update, or file transfer is running."),
                            ),
                    )
                    .child(switch_pill(cfg.warn_before_exit, t)),
            )
            // Card C: Exit Safety (`prepare-exit`)
            .child(
                div()
                    .w_full()
                    .p_3()
                    .rounded_md()
                    .bg(t.bg_light)
                    .border_1()
                    .border_color(t.hairline())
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
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(t.fg_bright)
                                            .child("Exit Safety — Spared from SIGTERM on Logout / Reboot"),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(t.fg_dim)
                                            .child("Checked (✓) apps are NOT auto-closed by `encore prepare-exit` so unsaved documents stay safe. Click to toggle."),
                                    ),
                            )
                            .child(small_button(
                                "add-never-sig-btn",
                                "+ Add app",
                                t,
                                cx.listener(|this, _, window, cx| {
                                    this.start_config_add(ConfigList::NeverSignal, window, cx)
                                }),
                            )),
                    )
                    .when(adding_sig, |d| {
                        d.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(input_box(t, self.input.clone()))
                                .child(small_button(
                                    "sig-apply",
                                    "Add",
                                    t,
                                    cx.listener(|this, _, window, cx| this.submit_input(window, cx)),
                                ))
                                .child(small_button(
                                    "sig-cancel",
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
                            .children(DEFAULT_NEVER_SIGNAL.iter().enumerate().map(|(i, &pat)| {
                                let protected = !cfg.signal_anyway.iter().any(|p| p == pat);
                                div()
                                    .id(ElementId::NamedInteger("sig-builtin".into(), i as u64))
                                    .px_2()
                                    .py(px(3.))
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
                                    .text_color(if protected { t.fg_bright } else { t.fg_dim })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle_builtin_never_signal(pat, cx)
                                    }))
                                    .child(if protected {
                                        format!("✓ {pat}")
                                    } else {
                                        format!("○ {pat}")
                                    })
                            }))
                            .children(cfg.never_signal.iter().enumerate().map(|(idx, val)| {
                                div()
                                    .id(ElementId::NamedInteger("sig-extra".into(), idx as u64))
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .px_2()
                                    .py(px(3.))
                                    .rounded_sm()
                                    .bg(t.tint(t.accent, 0.14))
                                    .border_1()
                                    .border_color(t.tint(t.accent, 0.40))
                                    .text_xs()
                                    .text_color(t.fg_bright)
                                    .cursor_pointer()
                                    .hover(move |s| s.border_color(t.red))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.remove_config_list_item(
                                            ConfigList::NeverSignal,
                                            idx,
                                            cx,
                                        )
                                    }))
                                    .child(format!("✓ {val}"))
                                    .child(div().text_color(t.fg_dim).child("×"))
                            })),
                    ),
            )
            .into_any_element()
    }

    /// Tab 4: Power-user rules + live `config.toml` preview.
    fn settings_tab_advanced(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = self.theme;
        let cfg = &self.config;

        let list_card = |title: &'static str,
                         desc: &'static str,
                         list: ConfigList,
                         items: &[String],
                         base_id: usize,
                         cx: &mut Context<Self>| {
            let adding = self.editing == Some(Editing::ConfigAdd(list));
            div()
                .w_full()
                .p_3()
                .rounded_md()
                .bg(t.bg_light)
                .border_1()
                .border_color(t.hairline())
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
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(t.fg_bright)
                                        .child(title),
                                )
                                .child(div().text_xs().text_color(t.fg_dim).child(desc)),
                        )
                        .child(small_button(
                            ElementId::NamedInteger("adv-add".into(), base_id as u64),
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
                                "adv-apply",
                                "Add",
                                t,
                                cx.listener(|this, _, window, cx| this.submit_input(window, cx)),
                            ))
                            .child(small_button(
                                "adv-cancel",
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
                            d.child(
                                div()
                                    .text_xs()
                                    .text_color(t.fg_dim)
                                    .child("None configured (using built-in defaults)"),
                            )
                        })
                        .children(items.iter().enumerate().map(|(idx, val)| {
                            div()
                                .id(ElementId::NamedInteger(
                                    "adv-chip".into(),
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
                                .border_color(t.hairline())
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
        };

        let toml_preview = toml::to_string_pretty(cfg)
            .unwrap_or_else(|e| format!("# could not render TOML: {e}"));

        div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3()
            .child(list_card(
                "Terminal emulator classes",
                "Classes inspected for shell working directories and foreground processes.",
                ConfigList::TerminalClasses,
                &cfg.terminal_classes,
                4000,
                cx,
            ))
            .child(list_card(
                "Standalone terminal foreground relaunch",
                "Optional CLI names (e.g. nvim, btop) automatically rerun inside standalone terminals. Not needed for tmux, zellij, or Herdr panes.",
                ConfigList::RelaunchForeground,
                &cfg.relaunch_foreground,
                1000,
                cx,
            ))
            .child(list_card(
                "Extra captured environment variables",
                "Additional env vars copied from running apps and re-applied on relaunch.",
                ConfigList::CaptureEnv,
                &cfg.capture_env,
                5000,
                cx,
            ))
            .child(list_card(
                "Extra busy-exit command patterns",
                "Additional foreground commands (or prefix* patterns) that trigger the pre-exit warning alongside migrations, builds, package updates, and working agents.",
                ConfigList::BusyCommands,
                &cfg.busy_commands,
                6000,
                cx,
            ))
            .child(
                div()
                    .w_full()
                    .p_3()
                    .rounded_md()
                    .bg(t.bg_light)
                    .border_1()
                    .border_color(t.hairline())
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.fg_bright)
                            .child("Live config.toml preview"),
                    )
                    .child(
                        div()
                            .w_full()
                            .p_2()
                            .rounded_sm()
                            .bg(t.bg_dark)
                            .border_1()
                            .border_color(t.hairline())
                            .font_family("monospace")
                            .text_xs()
                            .text_color(t.fg)
                            .child(toml_preview),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .p_3()
                    .rounded_md()
                    .bg(t.bg_light)
                    .border_1()
                    .border_color(t.hairline())
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.fg_bright)
                            .child("Built-in multi-window app commands (reference)"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(t.fg_dim)
                            .child("Used automatically for secondary windows; customize under [new_window_commands] in config.toml."),
                    )
                    .children(new_window::BUILTIN.iter().map(|(cls, argv)| {
                        div()
                            .font_family("monospace")
                            .text_xs()
                            .text_color(t.fg_dim)
                            .child(format!("{cls}  →  {}", argv.join(" ")))
                    })),
            )
            .into_any_element()
    }
}
