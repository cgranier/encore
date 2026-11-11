use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use encore::{capture, hypr, restore, store};
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(name = "encore", version, about = "Session save and restore for Hyprland on Omarchy")]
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
        /// Launch only windows that are not already open (compared by class)
        #[arg(long)]
        missing: bool,
        /// Seconds to watch for windows that ignored their placement rules
        /// (apps that hand off to a running instance) and move them
        #[arg(long, default_value_t = 20, value_name = "SECS")]
        fixup: u64,
        /// Do not move windows that ignored their placement rules
        #[arg(long, conflicts_with = "fixup")]
        no_fixup: bool,
    },
    /// List saved layouts
    List,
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
            println!("saved {} windows to {}", layout.windows.len(), path.display());
        }
        Cmd::Restore { name, dry_run, stagger, missing, fixup, no_fixup } => {
            let name = name.unwrap_or_else(|| store::AUTO.to_string());
            let layout = store::load(&name)?;
            let opts = restore::Options {
                dry_run,
                stagger: Duration::from_millis(stagger),
                missing_only: missing,
                fixup: if no_fixup { Duration::ZERO } else { Duration::from_secs(fixup) },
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
                    l.saved_at.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M")
                );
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

/// Events that change what a snapshot would contain.
const INTERESTING: &[&str] = &[
    "openwindow",
    "closewindow",
    "movewindow",
    "movewindowv2",
    "changefloatingmode",
    "fullscreen",
    "windowtitle",
    "windowtitlev2",
    "pin",
    "monitoradded",
    "monitorremoved",
];

fn write_auto() {
    match capture::snapshot(store::AUTO).and_then(|l| store::save(&l)) {
        Ok(path) => eprintln!("encore: wrote {}", path.display()),
        Err(e) => eprintln!("encore: autosave failed: {e:#}"),
    }
}

fn watch(debounce: Duration) -> Result<()> {
    // Hyprland never sends the first event on its own; take one snapshot now.
    write_auto();
    let events = hypr::Events::connect(Duration::from_millis(500))
        .context("subscribing to Hyprland events")?;
    let mut dirty_since: Option<Instant> = None;
    for ev in events {
        let ev = ev?;
        if INTERESTING.contains(&ev.name.as_str()) {
            dirty_since = Some(Instant::now());
        }
        if let Some(t) = dirty_since {
            if t.elapsed() >= debounce {
                write_auto();
                dirty_since = None;
            }
        }
    }
    // The socket closed: Hyprland is shutting down. Write once more so the
    // "last" layout reflects the final state.
    write_auto();
    Ok(())
}
