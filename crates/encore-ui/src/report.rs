//! How the window shows the result of a restore it started.

use encore::restore::Report;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Good,
    Plain,
    Warn,
    Bad,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub title: String,
    pub tone: Tone,
    pub items: Vec<String>,
}

fn pairs(items: &[(String, String)]) -> Vec<String> {
    items
        .iter()
        .map(|(what, why)| format!("{what}: {why}"))
        .collect()
}

/// The report's lists that have entries, most urgent first, each titled
/// with its count.
pub fn sections(r: &Report) -> Vec<Section> {
    let all = [
        ("Failed", Tone::Bad, pairs(&r.failed)),
        ("Still waiting to map", Tone::Warn, pairs(&r.unmapped)),
        ("Closed", Tone::Plain, r.closed.clone()),
        ("Launched", Tone::Good, r.launched.clone()),
        ("Moved to their workspace", Tone::Plain, pairs(&r.moved)),
        ("Not launched", Tone::Plain, pairs(&r.skipped)),
        ("Tiling & groups", Tone::Plain, pairs(&r.arranged)),
        ("Tiling not rebuilt", Tone::Warn, pairs(&r.not_arranged)),
        ("Notes", Tone::Warn, pairs(&r.notes)),
        (
            "Browser profiles marked as cleanly exited",
            Tone::Plain,
            pairs(&r.profiles_marked),
        ),
    ];
    all.into_iter()
        .filter(|(_, _, items)| !items.is_empty())
        .map(|(title, tone, items)| Section {
            title: format!("{title} ({})", items.len()),
            tone,
            items,
        })
        .collect()
}

/// One line for the status bar.
pub fn summary(name: &str, r: &Report) -> String {
    let mut text = if !r.closed.is_empty() {
        format!(
            "switched to `{name}`: closed {}, launched {}, not launched {}",
            r.closed.len(),
            r.launched.len(),
            r.skipped.len()
        )
    } else {
        format!(
            "restored `{name}`: launched {}, not launched {}",
            r.launched.len(),
            r.skipped.len()
        )
    };
    for (n, what) in [
        (r.moved.len(), "moved"),
        (r.unmapped.len(), "pending"),
        (r.failed.len(), "failed"),
    ] {
        if n > 0 {
            text.push_str(&format!(", {what} {n}"));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(a: &str, b: &str) -> (String, String) {
        (a.into(), b.into())
    }

    #[test]
    fn empty_lists_are_left_out_and_failures_come_first() {
        let r = Report {
            launched: vec!["kitty (~)".into(), "firefox".into()],
            skipped: vec![p("chromium", "already running (chromium on workspace 2)")],
            failed: vec![p("steam", "exec failed")],
            arranged: vec![p("workspace 1", "rebuilt")],
            ..Default::default()
        };
        let s = sections(&r);
        let titles: Vec<&str> = s.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "Failed (1)",
                "Launched (2)",
                "Not launched (1)",
                "Tiling & groups (1)"
            ]
        );
        assert_eq!(s[0].tone, Tone::Bad);
        assert_eq!(s[0].items, ["steam: exec failed"]);
        assert_eq!(
            s[2].items,
            ["chromium: already running (chromium on workspace 2)"]
        );
        assert!(sections(&Report::default()).is_empty());
    }

    #[test]
    fn summary_counts() {
        let r = Report {
            launched: vec!["a".into()],
            moved: vec![p("a", "3")],
            ..Default::default()
        };
        assert_eq!(
            summary("work", &r),
            "restored `work`: launched 1, not launched 0, moved 1"
        );
    }
}
