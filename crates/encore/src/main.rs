use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use encore::{busy, capture, config, doctor, guard, hypr, quit, restore, store, update, watch};
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(
    name = "encore",
    version,
    about = "Session save and restore for Hyprland on Omarchy"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Save the current window layout under a name
    Save {
        /// Layout name (default: the auto-saved "last")
        name: Option<String>,
        /// Save only a single workspace as a reusable template (omit ID to
        /// capture the currently active workspace)
        #[arg(long, num_args = 0..=1, default_missing_value = "active", value_name = "ID")]
        ws: Option<String>,
    },
    /// Relaunch the windows of a saved layout
    Restore {
        /// Layout name (default: "last")
        name: Option<String>,
        /// Stamp the layout onto one workspace instead of its saved workspaces
        /// (omit value for the active workspace, pass `empty` for the first
        /// empty workspace, or pass a numeric workspace ID)
        #[arg(long, num_args = 0..=1, default_missing_value = "active", value_name = "SPEC")]
        ws: Option<String>,
        /// When stamping onto a workspace (e.g. `--ws empty`), do not switch
        /// focus to the target workspace
        #[arg(long)]
        background: bool,
        /// Print the dispatch commands instead of running them
        #[arg(long)]
        dry_run: bool,
        /// Milliseconds to wait between launches (default: `restore_stagger_ms`
        /// in config.toml, or 250)
        #[arg(long)]
        stagger: Option<u64>,
        /// Seconds to wait before launching the first window (overrides
        /// `post_boot_delay_secs` when set)
        #[arg(long, value_name = "SECS")]
        delay: Option<u64>,
        /// Apply `post_boot_delay_secs` from config.toml before launching
        /// (used by the post-boot hook)
        #[arg(long)]
        post_boot: bool,
        /// Launch every window of the layout, also those already open. By
        /// default only windows that are not open are launched (compared
        /// by class)
        #[arg(long)]
        all: bool,
        /// Restore only saved windows whose `class` or `initial_class` matches
        /// this regular expression (repeatable). Non-matching windows are not
        /// launched, moved, or re-tiled. Exits with status 3 if nothing matches
        #[arg(long = "class", value_name = "REGEX")]
        class_filters: Vec<String>,
        /// Move already-open matching windows back to their saved workspace
        /// and floating geometry instead of skipping them untouched (enabled
        /// by default when `--class` is used unless `--no-reposition` is set)
        #[arg(long, conflicts_with = "all")]
        reposition: bool,
        /// Do not move already-open matching windows when using `--class`
        #[arg(long, conflicts_with = "reposition")]
        no_reposition: bool,
        /// The default since `--all` exists; still accepted
        #[arg(long, hide = true, conflicts_with = "all")]
        missing: bool,
        /// Seconds to watch for windows that ignored their placement rules
        /// (apps that hand off to a running instance) and move them
        #[arg(long, default_value_t = 20, value_name = "SECS")]
        fixup: u64,
        /// Do not move windows that ignored their placement rules (this
        /// also turns off rebuilding the tiling)
        #[arg(long, conflicts_with = "fixup")]
        no_fixup: bool,
        /// Do not rebuild the tiling of the workspaces windows went to
        #[arg(long)]
        no_arrange: bool,
        /// Rebuild the tiling only on workspaces that are not on screen
        #[arg(long)]
        no_arrange_on_screen: bool,
        /// Skip running per-layout on_enter / on_leave hooks
        #[arg(long)]
        no_hooks: bool,
        /// Output structured, privacy-safe JSON outcomes instead of text
        #[arg(long)]
        json: bool,
    },
    /// Switch the live session to a saved layout: snapshot the current session
    /// to "previous", gracefully close windows not in the target layout, and
    /// restore the target
    Switch {
        /// Target layout name (use "previous" to switch back)
        name: String,
        /// Print what would close, move, and launch without changing anything
        #[arg(long)]
        dry_run: bool,
        /// Milliseconds to wait between launches (default: `restore_stagger_ms`
        /// in config.toml, or 250)
        #[arg(long)]
        stagger: Option<u64>,
        /// Do not overwrite the "previous" rollback snapshot before switching
        #[arg(long)]
        no_save_previous: bool,
        /// Seconds to watch for windows that ignored their placement rules
        #[arg(long, default_value_t = 20, value_name = "SECS")]
        fixup: u64,
        /// Do not move windows that ignored their placement rules
        #[arg(long, conflicts_with = "fixup")]
        no_fixup: bool,
        /// Do not rebuild tiling on target workspaces
        #[arg(long)]
        no_arrange: bool,
        /// Rebuild tiling only on workspaces that are not on screen
        #[arg(long)]
        no_arrange_on_screen: bool,
        /// Skip running per-layout on_enter / on_leave hooks
        #[arg(long)]
        no_hooks: bool,
        /// Proceed even if a window being closed has an active agent or
        /// high-signal foreground command
        #[arg(long, short = 'f')]
        force: bool,
        /// Output structured, privacy-safe JSON outcomes instead of text
        #[arg(long)]
        json: bool,
    },
    /// List saved layouts
    List {
        /// Output structured JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// Show watcher, restore, and saved-layout status (for scripts and bar widgets)
    Status {
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Run a self-check of Hyprland IPC, watcher, sleep monitor, Omarchy hooks,
    /// browser tab restore, Herdr integration, and recent restore logs
    Doctor {
        /// Automatically repair common issues (watcher, Omarchy integration,
        /// stale temp files, initial snapshot, and closed browser settings)
        #[arg(long)]
        fix: bool,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Check GitHub Releases for a newer version of Encore (cached for 6 hours)
    CheckUpdate {
        /// Bypass the 6-hour cache and query GitHub now
        #[arg(long)]
        force: bool,
        /// Output structured JSON
        #[arg(long)]
        json: bool,
    },
    /// Download, verify, and install the latest Arch package release of Encore
    Update,
    /// Launch your default coding agent with the Encore skill to inspect,
    /// configure, or troubleshoot layouts
    Agent {
        /// Optional custom prompt (defaults to an interactive Encore checkup)
        #[arg(trailing_var_arg = true)]
        prompt: Vec<String>,
    },
    /// Print the name of the layout restored last (nothing if none was, or
    /// it has been deleted since)
    Restored,
    /// Delete a saved layout
    Delete { name: String },
    /// Print a layout as JSON (default: a fresh snapshot of the live session)
    Show { name: Option<String> },
    /// Follow Hyprland events and keep the "last" layout current
    Watch {
        /// Seconds of quiet before a change is written
        #[arg(long, default_value_t = 2)]
        debounce: u64,
    },
    /// Check whether any local coding agents are actively working or high-signal
    /// foreground commands (migrations, builds, package updates, transfers) are
    /// running. Exits 0 when idle and 2 when busy.
    CheckBusy {
        /// Output structured JSON (includes `enabled` from `warn_before_exit`)
        #[arg(long)]
        json: bool,
    },
    /// Before logout, reboot or shutdown: save "last", stop autosave for the
    /// rest of the session, and send SIGTERM to apps that own windows so
    /// they quit cleanly and save their own state. Waits for them with a
    /// bound, then returns. It does not log out, reboot or power off: run
    /// that afterwards
    PrepareExit {
        /// Print what would be saved, signalled and skipped, and why. Sends
        /// no signal and writes nothing
        #[arg(long)]
        dry_run: bool,
        /// Seconds to wait for signalled apps to exit
        #[arg(long, default_value_t = quit::DEFAULT_TIMEOUT.as_secs_f64(), value_name = "SECS")]
        timeout: f64,
        /// Abort with exit code 2 (before saving or stopping apps) if local
        /// coding agents or high-signal commands are active (respects
        /// `warn_before_exit` in config.toml; useful in `&&` exit chains)
        #[arg(long)]
        check_busy: bool,
        /// Override `--check-busy` and proceed even when active tasks are detected
        #[arg(long, short = 'f')]
        force: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Save { name, ws } => {
            let mut layout = match ws {
                Some(spec) => {
                    let Some(name) = name else {
                        anyhow::bail!(
                            "`encore save --ws` saves a single-workspace template and requires a layout name (e.g. `encore save dev-ws --ws`) so it does not overwrite `{}`",
                            store::AUTO
                        );
                    };
                    let ws_id = if spec == "active" {
                        None
                    } else {
                        Some(spec.parse::<i32>().with_context(|| {
                            format!("--ws expects a numeric workspace ID (got `{spec}`)")
                        })?)
                    };
                    capture::snapshot_workspace(&name, ws_id, &config::Config::load()?)?
                }
                None => {
                    let name = name.unwrap_or_else(|| store::AUTO.to_string());
                    capture::snapshot(&name)?
                }
            };
            if layout_kind(&layout.name) == "saved" {
                if let Ok(prev) = store::load(&layout.name) {
                    encore::model::carry_over_edits(&prev, &mut layout);
                }
            }
            let path = store::save(&layout)?;
            println!(
                "saved {} windows to {}",
                layout.windows.len(),
                path.display()
            );
        }
        Cmd::Restore {
            name,
            ws,
            background,
            dry_run,
            stagger,
            delay,
            post_boot,
            all,
            class_filters,
            reposition,
            no_reposition,
            missing: _,
            fixup,
            no_fixup,
            no_arrange,
            no_arrange_on_screen,
            no_hooks,
            json,
        } => {
            let cfg = config::Config::load().unwrap_or_default();
            let name = name.unwrap_or_else(|| store::AUTO.to_string());
            let mut layout = store::load(&name)?;
            let filtering_classes = !class_filters.is_empty();
            if filtering_classes {
                let mut compiled = Vec::with_capacity(class_filters.len());
                for pat in &class_filters {
                    let re = regex::Regex::new(pat)
                        .with_context(|| format!("invalid --class regex `{pat}`"))?;
                    compiled.push(re);
                }
                layout = restore::filter_layout_by_classes(&layout, &compiled);
                if layout.windows.is_empty() {
                    let empty = restore::Report::default();
                    if json {
                        let payload = empty.to_json_report(&name, dry_run);
                        println!("{}", serde_json::to_string_pretty(&payload)?);
                    } else {
                        eprintln!(
                            "no saved windows in `{name}` matched --class {}",
                            class_filters.join(", ")
                        );
                    }
                    std::process::exit(3);
                }
            }
            let stamping_ws = ws.is_some();
            let mut stamped_ws_id: Option<i32> = None;
            let mut focus_stamped_ws = false;
            if let Some(spec) = ws {
                if spec == "empty" || spec == "new" {
                    let (remapped, empty_id) = restore::remap_to_empty_workspace(&layout)?;
                    layout = remapped;
                    stamped_ws_id = Some(empty_id);
                    focus_stamped_ws = !background;
                    if !json {
                        println!(
                            "{} `{name}` onto empty workspace {empty_id}",
                            if dry_run { "would stamp" } else { "stamping" }
                        );
                    }
                } else {
                    let mons = hypr::monitors()?;
                    let focused = mons
                        .iter()
                        .find(|m| m.focused)
                        .or_else(|| mons.first())
                        .ok_or_else(|| anyhow::anyhow!("no Hyprland monitors available"))?;
                    let (target_id, target_name, target_mon) = if spec == "active" {
                        let nm = if focused.active_workspace.name.is_empty() {
                            focused.active_workspace.id.to_string()
                        } else {
                            focused.active_workspace.name.clone()
                        };
                        (focused.active_workspace.id, nm, focused)
                    } else {
                        let id = spec.parse::<i32>().with_context(|| {
                            format!(
                                "--ws expects `active`, `empty`, or a numeric workspace ID (got `{spec}`)"
                            )
                        })?;
                        let mon = hypr::workspaces()
                            .ok()
                            .and_then(|list| list.into_iter().find(|w| w.id == id))
                            .and_then(|w| mons.iter().find(|m| m.name == w.monitor))
                            .unwrap_or(focused);
                        (id, id.to_string(), mon)
                    };
                    layout =
                        restore::remap_to_workspace(&layout, target_id, &target_name, target_mon);
                    if let Some(m) = layout.monitors.first_mut() {
                        m.active_workspace_id = Some(target_id);
                        m.active_workspace_name = Some(target_name);
                    }
                    stamped_ws_id = Some(target_id);
                    focus_stamped_ws = !background && spec != "active";
                }
            }
            let stagger_ms = stagger.unwrap_or(cfg.restore_stagger_ms);
            let delay_secs = delay.unwrap_or(if post_boot {
                cfg.post_boot_delay_secs
            } else {
                0
            });
            let opts = restore::Options {
                dry_run,
                stagger: Duration::from_millis(stagger_ms),
                initial_delay: Duration::from_secs(delay_secs.min(300)),
                missing_only: !all && !stamping_ws,
                fixup: if no_fixup {
                    Duration::ZERO
                } else {
                    Duration::from_secs(fixup)
                },
                arrange: !no_arrange && !filtering_classes,
                arrange_on_screen: !no_arrange_on_screen,
                run_hooks: !no_hooks && !filtering_classes,
                force: false,
                quiet_dry_run: json,
                focus_workspaces: focus_stamped_ws,
                reposition_open: (reposition || (filtering_classes && !no_reposition))
                    && !all
                    && !stamping_ws,
                record_restored: !filtering_classes,
            };
            let mut report = restore::restore(&layout, &opts)?;
            report.target_workspace = stamped_ws_id;
            if json {
                print_restore_json(&name, &report, dry_run)?;
            } else {
                print_restore_report(&name, &report, dry_run);
            }
        }
        Cmd::Switch {
            name,
            dry_run,
            stagger,
            no_save_previous,
            fixup,
            no_fixup,
            no_arrange,
            no_arrange_on_screen,
            no_hooks,
            force,
            json,
        } => {
            let cfg = config::Config::load().unwrap_or_default();
            let layout = store::load(&name)?;
            let stagger_ms = stagger.unwrap_or(cfg.restore_stagger_ms);
            let opts = restore::Options {
                dry_run,
                stagger: Duration::from_millis(stagger_ms),
                initial_delay: Duration::ZERO,
                missing_only: true,
                fixup: if no_fixup {
                    Duration::ZERO
                } else {
                    Duration::from_secs(fixup)
                },
                arrange: !no_arrange,
                arrange_on_screen: !no_arrange_on_screen,
                run_hooks: !no_hooks,
                force,
                quiet_dry_run: json,
                focus_workspaces: false,
                reposition_open: false,
                record_restored: true,
            };
            let report = restore::switch(&layout, &opts, !no_save_previous)?;
            if json {
                print_restore_json(&name, &report, dry_run)?;
            } else {
                print_restore_report(&name, &report, dry_run);
            }
        }
        Cmd::List { json } => {
            let layouts = store::list()?;
            if json {
                let items: Vec<serde_json::Value> = layouts
                    .iter()
                    .map(layout_summary_json)
                    .collect();
                println!("{}", serde_json::to_string_pretty(&items)?);
            } else {
                if layouts.is_empty() {
                    println!("no layouts saved in {}", store::layouts_dir().display());
                }
                for l in layouts {
                    println!(
                        "{:<20} {:>3} windows  {}",
                        l.name,
                        l.windows.len(),
                        l.saved_at
                            .with_timezone(&chrono::Local)
                            .format("%Y-%m-%d %H:%M")
                    );
                }
            }
        }
        Cmd::Status { json } => {
            let layouts = store::list()?;
            let restored = store::restored();
            let watcher_running = guard::watcher_running();
            let restore_active = guard::restore_status() == guard::RestoreStatus::Active;
            let instance = guard::hyprland_instance();
            let session_ending = matches!(
                guard::ending_status(instance.as_deref()),
                guard::Ending::Active(_)
            );
            let monitor_profile = hypr::monitors().ok().and_then(|ms| {
                encore::model::monitor_profile_key_from_names(ms.iter().map(|m| m.name.as_str()))
            });
            let has_previous = layouts.iter().any(|l| l.name == store::PREVIOUS);
            let restore_transaction = restore::last_transaction_status(instance.as_deref());
            if json {
                let upd = update::cached_status();
                let payload = serde_json::json!({
                    "version": env!("CARGO_PKG_VERSION"),
                    "update": upd,
                    "restored": restored,
                    "watcher_running": watcher_running,
                    "restore_active": restore_active,
                    "session_ending": session_ending,
                    "monitor_profile": monitor_profile,
                    "has_previous": has_previous,
                    "restore_transaction": restore_transaction,
                    "layouts": layouts.iter().map(layout_summary_json).collect::<Vec<_>>(),
                });
                println!("{}", serde_json::to_string(&payload)?);
            } else {
                println!(
                    "active: {}",
                    restored.as_deref().unwrap_or("none")
                );
                println!(
                    "watcher: {}",
                    if watcher_running { "running" } else { "stopped" }
                );
                if let Some(mp) = &monitor_profile {
                    println!("monitor_profile: {mp}");
                }
                if restore_active {
                    println!("restore: active");
                }
                if session_ending {
                    println!("session: ending");
                }
                if let Some(tx) = &restore_transaction {
                    println!("restore_transaction: {:?} ({})", tx.status, tx.transaction_id);
                }
                println!("layouts: {}", layouts.len());
            }
        }
        Cmd::Doctor { fix, json } => {
            if fix {
                let res = doctor::fix();
                if json {
                    println!("{}", serde_json::to_string_pretty(&res)?);
                } else {
                    if res.actions.is_empty() {
                        println!("No automatic repairs needed.");
                    } else {
                        println!("Automatic repairs:");
                        for a in &res.actions {
                            let mark = if a.applied { "✓" } else { "!" };
                            println!("  [{mark}] {}: {}", a.name, a.detail);
                        }
                        println!();
                    }
                    println!("Encore v{} diagnostics", res.report.version);
                    for c in &res.report.checks {
                        println!("  [{}] {}: {}", c.status.symbol(), c.name, c.detail);
                        if let Some(hint) = &c.hint {
                            println!("      -> {hint}");
                        }
                    }
                }
                if res.report.has_failures() {
                    std::process::exit(1);
                }
            } else {
                let rep = doctor::run();
                if json {
                    println!("{}", serde_json::to_string_pretty(&rep)?);
                } else {
                    println!("Encore v{} diagnostics", rep.version);
                    for c in &rep.checks {
                        println!("  [{}] {}: {}", c.status.symbol(), c.name, c.detail);
                        if let Some(hint) = &c.hint {
                            println!("      -> {hint}");
                        }
                    }
                }
                if rep.has_failures() {
                    std::process::exit(1);
                }
            }
        }
        Cmd::CheckUpdate { force, json } => {
            let info = update::check_update(force);
            if json {
                println!("{}", serde_json::to_string_pretty(&info)?);
            } else if let Some(err) = &info.error {
                eprintln!("encore v{}: update check failed ({err})", info.current);
            } else if info.update_available {
                println!(
                    "encore v{}: update v{} available ({})",
                    info.current,
                    info.latest.as_deref().unwrap_or("?"),
                    info.release_url
                );
            } else {
                println!("encore v{} is up to date", info.current);
            }
        }
        Cmd::Update => update::run_self_update()?,
        Cmd::Agent { prompt } => {
            let joined = prompt.join(" ");
            let custom = (!joined.trim().is_empty()).then_some(joined.as_str());
            update::launch_agent(custom)?;
        }
        Cmd::Restored => {
            if let Some(name) = store::restored() {
                println!("{name}");
            }
        }
        Cmd::Delete { name } => {
            store::delete(&name)?;
            println!("deleted `{name}`");
        }
        Cmd::Show { name } => {
            let layout = match name {
                Some(n) => store::load(&n)?,
                None => capture::snapshot("snapshot")?,
            };
            println!("{}", serde_json::to_string_pretty(&layout)?);
        }
        Cmd::Watch { debounce } => watch(Duration::from_secs(debounce))?,
        Cmd::CheckBusy { json } => {
            let cfg = config::Config::load()?;
            let report = busy::detect(&cfg);
            if json {
                println!("{}", serde_json::to_string(&report)?);
            } else if report.items.is_empty() {
                println!("No active agents or high-signal commands detected.");
            } else {
                println!(
                    "{} active task(s) detected{}:",
                    report.items.len(),
                    if report.enabled {
                        ""
                    } else {
                        " (pre-exit warning disabled in config)"
                    }
                );
                for item in &report.items {
                    println!(
                        "  [{}] {} · {} — {}",
                        item.kind.short_label(),
                        item.program,
                        item.source,
                        item.detail
                    );
                }
            }
            if report.is_busy() {
                std::process::exit(2);
            }
        }
        Cmd::PrepareExit {
            dry_run,
            timeout,
            check_busy,
            force,
        } => {
            if !timeout.is_finite() || timeout < 0.0 {
                anyhow::bail!("--timeout must be a number of seconds, 0 or more");
            }
            match prepare_exit(
                dry_run,
                Duration::from_secs_f64(timeout.min(600.0)),
                check_busy,
                force,
            )? {
                PrepareExitOutcome::Ok => {}
                PrepareExitOutcome::PartialFailure => std::process::exit(1),
                PrepareExitOutcome::Blocked => std::process::exit(2),
            }
        }
    }
    Ok(())
}

fn print_restore_json(name: &str, report: &restore::Report, dry_run: bool) -> Result<()> {
    let payload = report.to_json_report(name, dry_run);
    println!("{}", serde_json::to_string_pretty(&payload)?);
    if !report.failed.is_empty() {
        std::process::exit(1);
    }
    Ok(())
}

fn print_restore_report(name: &str, report: &restore::Report, dry_run: bool) {
    let verb = if dry_run { "would launch" } else { "launched" };
    let pending_suffix = if report.unmapped.is_empty() {
        String::new()
    } else {
        format!(" ({} still pending)", report.unmapped.len())
    };
    if !report.closed.is_empty() {
        let close_verb = if dry_run { "would close" } else { "closed" };
        println!(
            "{close_verb} {} window(s), {verb} {} window(s) from `{name}`{pending_suffix}",
            report.closed.len(),
            report.launched.len()
        );
    } else if report.launched.is_empty() && !report.moved.is_empty() {
        let move_verb = if dry_run { "would move" } else { "moved" };
        println!(
            "{move_verb} {} window(s) from `{name}`{pending_suffix}",
            report.moved.len()
        );
    } else {
        println!(
            "{verb} {} window(s) from `{name}`{pending_suffix}",
            report.launched.len()
        );
    }
    for label in &report.closed {
        let cv = if dry_run { "would close" } else { "closed" };
        println!("  {cv} {label}");
    }
    for (label, why) in &report.skipped {
        println!("  skipped {label}: {why}");
    }
    for (label, ws) in &report.moved {
        let mv = if dry_run { "would move" } else { "moved" };
        println!("  {mv} {label} to workspace {ws}");
    }
    for (label, why) in &report.unmapped {
        println!("  pending {label}: {why}");
    }
    for (ws, what) in &report.arranged {
        println!("  arranged {ws}: {what}");
    }
    for (what, why) in &report.not_arranged {
        println!("  not arranged {what}: {why}");
    }
    let mark = if dry_run { "would mark" } else { "marked" };
    for (prefs, was) in &report.profiles_marked {
        println!("  {mark} {prefs} as cleanly exited (exit_type was {was})");
    }
    for (label, why) in &report.notes {
        println!("  note {label}: {why}");
    }
    for (label, why) in &report.failed {
        eprintln!("  failed {label}: {why}");
    }
    if !report.failed.is_empty() {
        eprintln!("{} window(s) failed", report.failed.len());
        std::process::exit(1);
    }
}

fn layout_kind(name: &str) -> &'static str {
    if name == store::AUTO {
        "auto"
    } else if name == store::PREVIOUS {
        "previous"
    } else if store::is_profile_layout(name) {
        "profile"
    } else if name == "last-skipped" {
        "skipped"
    } else if (1..=store::BACKUPS).any(|n| name == format!("{}-{n}", store::AUTO)) {
        "backup"
    } else {
        "saved"
    }
}

fn layout_summary_json(l: &encore::model::Layout) -> serde_json::Value {
    let mut classes: Vec<&str> = Vec::new();
    let mut workspaces: Vec<i32> = Vec::new();
    for w in &l.windows {
        if !w.disabled {
            if !w.class.is_empty() && !classes.contains(&w.class.as_str()) && classes.len() < 8 {
                classes.push(&w.class);
            }
            if !workspaces.contains(&w.workspace_id) {
                workspaces.push(w.workspace_id);
            }
        }
    }
    serde_json::json!({
        "name": l.name,
        "kind": layout_kind(&l.name),
        "windows": l.windows.len(),
        "workspaces": workspaces.len(),
        "classes": classes,
        "saved_at": l.saved_at.to_rfc3339(),
        "saved_local": l.saved_at
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M")
            .to_string(),
    })
}

enum PrepareExitOutcome {
    Ok,
    PartialFailure,
    Blocked,
}

/// `encore prepare-exit`. By default stays backwards-compatible with `;`-chained
/// hooks (warns if busy, still saves `last`, parks Herdr, and signals apps).
/// When `check_busy` is true (and `warn_before_exit` is enabled without `--force`),
/// returns `Blocked` (exit code 2) before modifying any session state.
fn prepare_exit(
    dry_run: bool,
    timeout: Duration,
    check_busy: bool,
    force: bool,
) -> Result<PrepareExitOutcome> {
    let (cfg, config_broken) = match config::Config::load() {
        Ok(c) => (c, false),
        Err(e) => {
            eprintln!(
                "encore: {e:#}; saving `{}` and pausing autosave, but skipping Herdr park and app signals so custom `never_signal` rules are not bypassed",
                store::AUTO
            );
            (config::Config::default(), true)
        }
    };

    // 0. Pre-exit busy check: always surface active tasks when `warn_before_exit`
    //    is enabled (unless `--force`), and abort cleanly before modifying any
    //    session state when `--check-busy` is passed.
    if cfg.warn_before_exit && !force {
        let report = busy::detect(&cfg);
        if report.is_busy() {
            if dry_run {
                let verb = if check_busy {
                    "would block exit"
                } else {
                    "warning"
                };
                println!(
                    "{verb}: {} active task(s) detected (pass --force to skip check):",
                    report.items.len()
                );
                for item in &report.items {
                    println!(
                        "  [{}] {} · {} — {}",
                        item.kind.short_label(),
                        item.program,
                        item.source,
                        item.detail
                    );
                }
            } else if check_busy {
                eprintln!(
                    "encore: refusing prepare-exit — {} active task(s) in progress:",
                    report.items.len()
                );
                for item in &report.items {
                    eprintln!(
                        "  [{}] {} · {} — {}",
                        item.kind.short_label(),
                        item.program,
                        item.source,
                        item.detail
                    );
                }
                eprintln!(
                    "encore: finish or interrupt them first, or re-run with `encore prepare-exit --force`."
                );
                return Ok(PrepareExitOutcome::Blocked);
            } else {
                eprintln!(
                    "encore: warning — {} active task(s) in progress (use `encore-menu exit` or `--check-busy` to guard exit):",
                    report.items.len()
                );
                for item in &report.items {
                    eprintln!(
                        "  [{}] {} · {} — {}",
                        item.kind.short_label(),
                        item.program,
                        item.source,
                        item.detail
                    );
                }
            }
        }
    }

    let snap = capture::snapshot_with(store::AUTO, &cfg)?;
    let instance = guard::hyprland_instance();
    let mut ok = !config_broken;

    // 1. The final snapshot, unless that would replace a good `last` with a
    //    worse one.
    let already = matches!(
        guard::ending_status(instance.as_deref()),
        guard::Ending::Active(_)
    );
    let restore_settle = watch::Timing::default().restore_settle;
    let keep_last = if already {
        Some("prepare-exit already ran in this session; keeping the snapshot it saved")
    } else if matches!(
        guard::restore_status(),
        guard::RestoreStatus::Active
    ) || matches!(
        guard::restore_status(),
        guard::RestoreStatus::Ended(ago) if ago < restore_settle
    ) {
        Some("a restore is running or just finished, so the session is incomplete")
    } else if watch::launchable_count(&snap) == 0 {
        Some("no window to restore is open")
    } else {
        None
    };
    let path = store::path_for(store::AUTO)?;
    match (keep_last, dry_run) {
        (Some(why), _) => println!("not saving `{}`: {why}", store::AUTO),
        (None, true) => println!(
            "would save {} window(s) to {}",
            snap.windows.len(),
            path.display()
        ),
        (None, false) => {}
    }
    // 2. Hold the watcher off before saving, so nothing it sees while the
    //    apps quit can replace this snapshot.
    if dry_run {
        println!(
            "would stop autosave for the rest of this session (at most {}s)",
            guard::ENDING_EXPIRY.as_secs()
        );
    } else {
        match &instance {
            Some(i) => match guard::mark_ending_in(&store::state_dir(), i) {
                Ok(()) => println!(
                    "autosave stopped for the rest of this session (at most {}s)",
                    guard::ENDING_EXPIRY.as_secs()
                ),
                Err(e) => {
                    eprintln!("encore: could not stop autosave: {e:#}");
                    ok = false;
                }
            },
            None => {
                eprintln!("encore: HYPRLAND_INSTANCE_SIGNATURE is not set; autosave not stopped");
                ok = false;
            }
        }
        if keep_last.is_none() {
            match store::save(&snap) {
                Ok(p) => println!("saved {} window(s) to {}", snap.windows.len(), p.display()),
                Err(e) => {
                    eprintln!("encore: saving `{}` failed: {e:#}", store::AUTO);
                    ok = false;
                }
            }
        }
    }

    let finish = |ok: bool| {
        if ok {
            PrepareExitOutcome::Ok
        } else {
            PrepareExitOutcome::PartialFailure
        }
    };
    if config_broken {
        println!(
            "skipping Herdr park and app SIGTERM because config.toml could not be parsed (fix config.toml to restore custom `never_signal` rules)"
        );
        return Ok(finish(ok));
    }

    // 3. Cleanly park herdr-core (if running) so kept local panes shut down
    //    gracefully instead of dying unexpectedly on logout/reboot.
    if cfg.restore_herdr_sessions {
        if let Some(res) = encore::herdr::park_server(dry_run) {
            match res {
                Ok(msg) => println!("{msg}"),
                Err(err) => eprintln!("encore: {err}"),
            }
        }
    }

    // 4. Ask the apps to quit.
    let plan = quit::plan_live(&snap.windows, &cfg)?;
    let label = |pid: i32, name: &str, classes: &[String]| {
        format!("pid {pid} {name} ({})", classes.join(", "))
    };
    for s in &plan.skip {
        println!("skip {}: {}", label(s.pid, &s.name, &s.classes), s.reason);
    }
    if dry_run {
        for t in &plan.signal {
            println!(
                "would send SIGTERM to {}",
                label(t.pid, &t.name, &t.classes)
            );
        }
        println!(
            "would wait up to {}s for {} app(s) to exit",
            timeout.as_secs_f64(),
            plan.signal.len()
        );
        return Ok(finish(ok));
    }
    let uid = quit::Context::current()?.uid;
    let mut sent = Vec::new();
    for t in &plan.signal {
        match quit::send_term(t, uid) {
            Ok(()) => {
                println!("sent SIGTERM to {}", label(t.pid, &t.name, &t.classes));
                sent.push(t.clone());
            }
            Err(e) => println!("not signalled {}: {e:#}", label(t.pid, &t.name, &t.classes)),
        }
    }
    if sent.is_empty() {
        return Ok(finish(ok));
    }
    let waited = quit::wait_for_exit(
        &sent,
        timeout,
        Duration::from_millis(100),
        quit::alive,
        std::thread::sleep,
        Instant::now,
    );
    println!(
        "{} of {} app(s) exited in {:.1}s",
        waited.exited.len(),
        sent.len(),
        waited.elapsed.as_secs_f64()
    );
    for t in sent.iter().filter(|t| waited.running.contains(&t.pid)) {
        println!(
            "still running: {} (left to the logout or power-off)",
            label(t.pid, &t.name, &t.classes)
        );
    }
    Ok(finish(ok))
}

fn watch(debounce: Duration) -> Result<()> {
    // One watcher per user; the lock is released when this process exits.
    let _lock = guard::WatchLock::acquire()?;
    // A `session-ending` marker from an earlier session, or one left by a
    // cancelled logout, must not keep autosave off.
    let instance = guard::hyprland_instance();
    if guard::clear_stale_ending_in(
        &store::state_dir(),
        std::time::SystemTime::now(),
        instance.as_deref(),
    ) {
        eprintln!("encore: removed a stale session-ending marker");
    }
    let ending = || {
        matches!(
            guard::ending_status(instance.as_deref()),
            guard::Ending::Active(_)
        )
    };
    let timing = watch::Timing {
        debounce,
        ..Default::default()
    };
    let now = Instant::now();
    // If `last.json` already exists, hold off the first snapshot briefly so
    // `encore-watch.service` starting at login cannot race `post-boot-restore.sh`
    // before it acquires `restore.lock`.
    let mut w = if store::load(store::AUTO).is_ok() {
        watch::Watcher::with_initial_delay(timing, now, Duration::from_secs(10))
    } else {
        watch::Watcher::new(timing, now)
    };
    let initial_mon_key = hypr::monitors().ok().and_then(|ms| {
        encore::model::monitor_profile_key_from_names(ms.iter().map(|m| m.name.as_str()))
    });
    let mut mon_tracker = watch::MonitorTracker::new(initial_mon_key, Duration::from_secs(3));
    let sleep_rx = spawn_sleep_monitor();
    let mut sleeping = false;
    let mut wake_reflow_at: Option<Instant> = None;
    let mut mode_memory = encore::mode_memory::ModeMemory::default();
    let mut preserve_modes = config::Config::load()
        .map(|c| c.preserve_dwindle_across_modes)
        .unwrap_or(true);
    let mut next_cfg_check = now + Duration::from_secs(5);
    let mut last_ws_sig: Vec<(i32, String, String, i32)> = Vec::new();
    let mut last_client_observe = now - Duration::from_secs(10);
    if preserve_modes {
        if let (Ok(wss), Ok(cls)) = (hypr::workspaces(), hypr::clients()) {
            last_ws_sig = wss
                .iter()
                .map(|ws| (ws.id, ws.name.clone(), ws.tiled_layout.clone(), ws.windows))
                .collect();
            mode_memory.observe(now, &wss, &cls);
            last_client_observe = now;
        }
    }
    let mut events = hypr::Events::connect(w.next_deadline(now).min(Duration::from_millis(500)))
        .context("subscribing to Hyprland events")?;
    while let Some(ev) = events.next() {
        let ev = ev?;
        let now = Instant::now();
        if now >= next_cfg_check {
            preserve_modes = config::Config::load()
                .map(|c| c.preserve_dwindle_across_modes)
                .unwrap_or(true);
            next_cfg_check = now + Duration::from_secs(5);
        }
        while let Ok(entering_sleep) = sleep_rx.try_recv() {
            if entering_sleep {
                let reflow_pending = wake_reflow_at.is_some() || mon_tracker.pending();
                sleeping = true;
                wake_reflow_at = None;
                eprintln!("encore: system suspending; pausing autosave until wake");
                if !reflow_pending
                    && !ending()
                    && guard::restore_status() != guard::RestoreStatus::Active
                {
                    autosave(&mut w, &ending);
                }
            } else {
                sleeping = false;
                wake_reflow_at = Some(now + Duration::from_secs(4));
                eprintln!("encore: system resumed from sleep; scheduling workspace reflow");
            }
        }
        if !sleeping {
            w.event(now, &ev.name);
            mon_tracker.on_event(now, &ev.name);
        }
        if !sleeping
            && !ending()
            && guard::restore_status() != guard::RestoreStatus::Active
            && restore::has_pending_restore()
            && matches!(ev.name.as_str(), "openwindow" | "closewindow" | hypr::TICK)
        {
            if let Some((layout_name, rep)) = restore::reconcile_pending_restore() {
                if !rep.moved.is_empty()
                    || !rep.arranged.is_empty()
                    || !rep.not_arranged.is_empty()
                {
                    eprintln!(
                        "encore: reconciled late arrival(s) for `{layout_name}` (moved {}, arranged {}, not_arranged {})",
                        rep.moved.len(),
                        rep.arranged.len(),
                        rep.not_arranged.len()
                    );
                }
            }
        }
        if !sleeping
            && preserve_modes
            && !ending()
            && guard::restore_status() != guard::RestoreStatus::Active
        {
            let mode_ev = matches!(
                ev.name.as_str(),
                "openwindow"
                    | "closewindow"
                    | "movewindow"
                    | "movewindowv2"
                    | "changefloatingmode"
                    | "fullscreen"
                    | "activewindow"
                    | "workspace"
                    | "workspacev2"
                    | "configreloaded"
            );
            if let Ok(wss) = hypr::workspaces() {
                let sig: Vec<(i32, String, String, i32)> = wss
                    .iter()
                    .map(|ws| (ws.id, ws.name.clone(), ws.tiled_layout.clone(), ws.windows))
                    .collect();
                let ws_changed = sig != last_ws_sig;
                let stale_clients = now.saturating_duration_since(last_client_observe)
                    >= Duration::from_secs(2);
                if mode_ev || ws_changed || stale_clients {
                    last_ws_sig = sig;
                    if let Ok(cls) = hypr::clients() {
                        mode_memory.observe(now, &wss, &cls);
                        last_client_observe = now;
                    }
                }
            }
            for pending in mode_memory.take_due(now) {
                let ws_label = if pending.ws_id > 0 {
                    pending.ws_id.to_string()
                } else {
                    pending.ws_name.clone()
                };
                match restore::restore_dwindle_tree(
                    pending.ws_id,
                    &pending.ws_name,
                    &pending.saved.entries,
                ) {
                    Ok(Some(msg)) => {
                        eprintln!("encore: restored dwindle split tree on workspace {ws_label} ({msg})");
                        if let (Ok(wss), Ok(cls)) = (hypr::workspaces(), hypr::clients()) {
                            mode_memory.observe(Instant::now(), &wss, &cls);
                            last_client_observe = Instant::now();
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        eprintln!(
                            "encore: could not restore dwindle tree on workspace {ws_label}: {e:#}"
                        );
                    }
                }
            }
        }
        if !sleeping
            && wake_reflow_at.is_some_and(|t| now >= t)
            && !ending()
            && guard::restore_status() != guard::RestoreStatus::Active
        {
            wake_reflow_at = None;
            reflow_for_current_monitors("wake from sleep");
        }
        if !sleeping
            && mon_tracker.due(now)
            && !ending()
            && guard::restore_status() != guard::RestoreStatus::Active
        {
            let new_key = hypr::monitors().ok().and_then(|ms| {
                encore::model::monitor_profile_key_from_names(ms.iter().map(|m| m.name.as_str()))
            });
            if let Some(key) = mon_tracker.settle_key(new_key) {
                reflow_for_profile_key(&key, "monitor topology change");
            }
        }
        let was_ending = w.ending();
        // Hold autosave while a wake or dock/undock reflow is pending; otherwise
        // the 2 s autosave debounce fires before the 3–4 s reflow window and
        // overwrites the target monitor profile with the scrambled layout.
        let reflow_pending = wake_reflow_at.is_some() || mon_tracker.pending();
        let due = !sleeping
            && !reflow_pending
            && w.poll_session(now, ending, guard::restore_status);
        if w.ending() != was_ending {
            if w.ending() {
                eprintln!("encore: the session is ending (prepare-exit); not saving");
            } else {
                eprintln!("encore: the session-ending hold is over; saving again");
            }
        }
        if due {
            autosave(&mut w, &ending);
        }
        let now2 = Instant::now();
        let mut next = w.next_deadline(now2);
        if let Some(md) = mon_tracker.next_deadline(now2) {
            next = next.min(md.max(Duration::from_millis(100)));
        }
        if let Some(wt) = wake_reflow_at {
            next = next.min(wt.saturating_duration_since(now2).max(Duration::from_millis(100)));
        }
        if !sleeping && preserve_modes {
            let poll = mode_memory
                .next_deadline(now2)
                .map(|d| d.max(Duration::from_millis(50)))
                .unwrap_or(Duration::from_millis(500));
            next = next.min(poll);
        }
        if sleeping {
            next = next.min(Duration::from_secs(2));
        }
        let _ = events.set_timeout(next);
    }
    // The socket closed: Hyprland is exiting (logout, crash). Windows may be
    // half closed by now, so deliberately do not write.
    Ok(())
}

/// Spawn a lightweight background thread monitoring systemd-logind's
/// `PrepareForSleep(bool)` signal via `gdbus` (falling back to `dbus-monitor`).
/// Sends `true` on suspend and `false` on wake; silently idles if neither
/// tool is installed.
fn spawn_sleep_monitor() -> mpsc::Receiver<bool> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let child = Command::new("gdbus")
            .args([
                "monitor",
                "--system",
                "--dest",
                "org.freedesktop.login1",
                "--object-path",
                "/org/freedesktop/login1",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .or_else(|_| {
                Command::new("dbus-monitor")
                    .args([
                        "--system",
                        "type='signal',interface='org.freedesktop.login1.Manager',member='PrepareForSleep'",
                    ])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
            });
        let Ok(mut child) = child else { return };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            return;
        };
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if let Some(entering_sleep) = watch::parse_prepare_for_sleep(&line) {
                if tx.send(entering_sleep).is_err() {
                    break;
                }
            }
        }
        let _ = child.kill();
        let _ = child.wait();
    });
    rx
}

fn reflow_for_current_monitors(reason: &str) {
    let Some(key) = hypr::monitors().ok().and_then(|ms| {
        encore::model::monitor_profile_key_from_names(ms.iter().map(|m| m.name.as_str()))
    }) else {
        return;
    };
    reflow_for_profile_key(&key, reason);
}

fn reflow_for_profile_key(key: &str, reason: &str) {
    let cfg = config::Config::load().unwrap_or_default();
    if !cfg.auto_monitor_profiles {
        return;
    }
    let layout = store::profile_layout_name(key)
        .and_then(|name| store::load(&name).ok())
        .or_else(|| {
            store::load(store::AUTO).ok().filter(|l| {
                encore::model::monitor_profile_key(&l.monitors).as_deref() == Some(key)
            })
        });
    let Some(prof_layout) = layout else {
        return;
    };
    match restore::reflow_to_layout(&prof_layout) {
        Ok(rep) if !rep.moved.is_empty() || !rep.arranged.is_empty() => eprintln!(
            "encore: {reason} (`{key}`); moved {} window(s), arranged {} item(s)",
            rep.moved.len(),
            rep.arranged.len()
        ),
        Ok(_) => eprintln!("encore: {reason} (`{key}`); layout already in place"),
        Err(e) => eprintln!("encore: reflow after {reason} (`{key}`) failed: {e:#}"),
    }
}

/// Take a snapshot and write it to `last` if the watch rules allow.
fn autosave(w: &mut watch::Watcher, ending: &impl Fn() -> bool) {
    let cfg = config::Config::load().unwrap_or_default();
    let snap = match capture::snapshot_with(store::AUTO, &cfg) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("encore: snapshot failed: {e:#}");
            return w.failed(Instant::now());
        }
    };
    // Re-check `session-ending` after snapshot so a concurrent `prepare-exit`
    // is never clobbered by a snapshot taken just before it.
    if ending() {
        return;
    }
    // Re-read every time: `encore save`, the UI or a restore may have changed it.
    let last = store::load(store::AUTO).ok();
    let now = Instant::now();
    match w.decide(now, &snap, last.as_ref()) {
        watch::Decision::Write => match store::save(&snap) {
            Ok(path) => {
                eprintln!(
                    "encore: wrote {} window(s) to {}",
                    snap.windows.len(),
                    path.display()
                );
                if cfg.auto_monitor_profiles {
                    if let Some(key) = encore::model::monitor_profile_key(&snap.monitors) {
                        if let Some(prof_name) = store::profile_layout_name(&key) {
                            let mut prof = snap.clone();
                            prof.name = prof_name;
                            let _ = store::save(&prof);
                        }
                    }
                }
            }
            Err(e) => {
                eprintln!("encore: autosave failed: {e:#}");
                w.failed(now);
            }
        },
        watch::Decision::Shrinking { missing, wait } => eprintln!(
            "encore: {missing} window(s) of `{}` are gone; not saving for another {}s",
            store::AUTO,
            wait.as_secs()
        ),
        watch::Decision::Unchanged | watch::Decision::Empty => {}
    }
}
