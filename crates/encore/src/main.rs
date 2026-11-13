use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use encore::{capture, guard, hypr, restore, store, watch};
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
    },
    /// Relaunch the windows of a saved layout
    Restore {
        /// Layout name (default: "last")
        name: Option<String>,
        /// Print the dispatch commands instead of running them
        #[arg(long)]
        dry_run: bool,
        /// Milliseconds to wait between launches
        #[arg(long, default_value_t = 250)]
        stagger: u64,
        /// Launch every window of the layout, also those already open. By
        /// default only windows that are not open are launched (compared
        /// by class)
        #[arg(long)]
        all: bool,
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
    },
    /// List saved layouts
    List,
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
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Save { name } => {
            let name = name.unwrap_or_else(|| store::AUTO.to_string());
            let layout = capture::snapshot(&name)?;
            let path = store::save(&layout)?;
            println!(
                "saved {} windows to {}",
                layout.windows.len(),
                path.display()
            );
        }
        Cmd::Restore {
            name,
            dry_run,
            stagger,
            all,
            missing: _,
            fixup,
            no_fixup,
            no_arrange,
            no_arrange_on_screen,
        } => {
            let name = name.unwrap_or_else(|| store::AUTO.to_string());
            let layout = store::load(&name)?;
            let opts = restore::Options {
                dry_run,
                stagger: Duration::from_millis(stagger),
                missing_only: !all,
                fixup: if no_fixup {
                    Duration::ZERO
                } else {
                    Duration::from_secs(fixup)
                },
                arrange: !no_arrange,
                arrange_on_screen: !no_arrange_on_screen,
            };
            let report = restore::restore(&layout, &opts)?;
            let verb = if dry_run { "would launch" } else { "launched" };
            println!("{verb} {} window(s) from `{name}`", report.launched.len());
            for (label, why) in &report.skipped {
                println!("  skipped {label}: {why}");
            }
            for (label, ws) in &report.moved {
                println!("  moved {label} to workspace {ws}");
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
        Cmd::List => {
            let layouts = store::list()?;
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
    }
    Ok(())
}

fn watch(debounce: Duration) -> Result<()> {
    // One watcher per user; the lock is released when this process exits.
    let _lock = guard::WatchLock::acquire()?;
    let timing = watch::Timing {
        debounce,
        ..Default::default()
    };
    let mut w = watch::Watcher::new(timing, Instant::now());
    let events = hypr::Events::connect(Duration::from_millis(500))
        .context("subscribing to Hyprland events")?;
    for ev in events {
        let ev = ev?;
        let now = Instant::now();
        w.event(now, &ev.name);
        if w.poll(now, guard::restore_status) {
            autosave(&mut w);
        }
    }
    // The socket closed: Hyprland is exiting (logout, crash). Windows may be
    // half closed by now, so deliberately do not write.
    Ok(())
}

/// Take a snapshot and write it to `last` if the watch rules allow.
fn autosave(w: &mut watch::Watcher) {
    let snap = match capture::snapshot(store::AUTO) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("encore: snapshot failed: {e:#}");
            return w.failed(Instant::now());
        }
    };
    // Re-read every time: `encore save`, the UI or a restore may have changed it.
    let last = store::load(store::AUTO).ok();
    let now = Instant::now();
    match w.decide(now, &snap, last.as_ref()) {
        watch::Decision::Write => match store::save(&snap) {
            Ok(path) => eprintln!(
                "encore: wrote {} window(s) to {}",
                snap.windows.len(),
                path.display()
            ),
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
