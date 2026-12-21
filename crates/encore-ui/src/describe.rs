//! What a window row says about how restore brings the window back. The
//! classification is the engine's ([`restore::method`]); this only words it.

use encore::model::WindowEntry;
use encore::restore::{self, Method};

/// The row's "how it comes back" line.
pub struct HowLine {
    pub method: Method,
    pub text: String,
}

pub fn how(w: &WindowEntry) -> HowLine {
    let method = restore::method(w);
    let mut text = method.describe().to_string();
    if let (Method::Terminal { foreground: false }, Some(t)) = (method, &w.launch.terminal) {
        if let Some(f) = &t.foreground {
            text.push_str(&format!(
                " ({} was running in it; not rerun unless listed under relaunch_foreground)",
                f.name
            ));
        }
    }
    if method == Method::DesktopEntry {
        if let Some(id) = w.launch.desktop.as_ref().and_then(|d| d.id.as_deref()) {
            text.push_str(&format!(" ({id})"));
        }
    }
    HowLine { method, text }
}

/// The command shown under the line: what runs, or for a window that is
/// not launched, what would run if it were.
pub fn command(w: &WindowEntry) -> String {
    w.shell_command()
        .unwrap_or_else(|| "(no launch command recorded)".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use encore::model::{ForegroundProcess, Launch, TerminalHint};
    use encore::terminal::TerminalKind;

    fn term(relaunch: bool) -> WindowEntry {
        WindowEntry {
            class: "Alacritty".into(),
            launch: Launch {
                argv: vec!["alacritty".into()],
                terminal: Some(TerminalHint {
                    kind: TerminalKind::Alacritty,
                    shell_cwd: Some("/home/u".into()),
                    shell: Some("bash".into()),
                    foreground: Some(ForegroundProcess {
                        name: "nvim".into(),
                        argv: vec!["nvim".into()],
                        cwd: None,
                    }),
                    relaunch_foreground: relaunch,
                    multiplexer: None,
                }),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn a_terminal_names_the_program_it_does_not_rerun() {
        let h = how(&term(false));
        assert_eq!(h.method, Method::Terminal { foreground: false });
        assert!(h.text.contains("nvim was running"), "{}", h.text);
        let h = how(&term(true));
        assert!(!h.text.contains("was running"), "{}", h.text);
        assert!(command(&term(true)).contains("nvim"));
    }

    #[test]
    fn disabled_and_no_command_are_worded_as_not_launched() {
        let mut w = term(false);
        w.disabled = true;
        assert!(how(&w).text.starts_with("not launched"));
        let w = WindowEntry::default();
        assert_eq!(how(&w).method, Method::NoCommand);
        assert_eq!(command(&w), "(no launch command recorded)");
    }
}
