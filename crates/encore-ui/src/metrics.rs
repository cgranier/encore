//! Layout metrics, friendly display labels, and responsive grid math for `encore-ui`.

use chrono::{DateTime, Local, Utc};
use encore::store;

/// Logical pixel tokens tuned to the reference layout and fractional scaling.
pub const SIDEBAR_WIDTH: f32 = 228.0;
pub const PAGE_PADDING: f32 = 24.0;
pub const GRID_GAP: f32 = 16.0;

pub const RADIUS_MEDIUM: f32 = 8.0;

pub const APP_ICON_LARGE: f32 = 40.0;
pub const APP_ICON_MEDIUM: f32 = 28.0;
pub const APP_ICON_SMALL: f32 = 18.0;

/// Compute `(columns, card_width)` for a monitor's workspace preview grid so
/// cards fill the available width evenly with zero dead margin on the right.
pub fn responsive_grid(avail_w: f32, count: usize, gap: f32) -> (usize, f32) {
    let avail_w = avail_w.max(180.0);
    // Aim for ~220px minimum preview width so 3 columns fit comfortably at
    // standard desktop/laptop widths, collapsing smoothly to 2 or 1 when narrow.
    let max_cols = ((avail_w + gap) / (205.0 + gap))
        .floor()
        .clamp(1.0, 4.0) as usize;
    let cols = if count == 0 {
        1
    } else {
        count.min(max_cols).max(1)
    };
    let raw_w = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32).floor();
    let card_w = if count <= 2 {
        raw_w.min(340.0)
    } else {
        raw_w
    }
    .max(140.0);
    (cols, card_w)
}

/// Human-friendly display title for a layout (preserving the underlying storage
/// name for CLI / file operations).
pub fn friendly_layout_name(name: &str, saved_at: DateTime<Utc>) -> String {
    if name == store::AUTO {
        return "Latest autosave".into();
    }
    if name == store::PREVIOUS {
        return "Previous session".into();
    }
    if name == "last-skipped" {
        return "Skipped login restore".into();
    }
    if let Some(profile) = name.strip_prefix(store::PROFILE_PREFIX) {
        return profile.replace('_', " + ");
    }
    if is_backup_name(name) {
        return friendly_timestamp(saved_at);
    }
    name.to_string()
}

/// Whether `name` is one of the rotated autosave backups (`last-1` .. `last-N`).
pub fn is_backup_name(name: &str) -> bool {
    (1..=store::BACKUPS).any(|n| name == format!("{}-{n}", store::AUTO))
}

/// Format a timestamp concisely relative to today (`Today, 14:55` or `Dec 26, 21:30`).
pub fn friendly_timestamp(ts: DateTime<Utc>) -> String {
    let local = ts.with_timezone(&Local);
    let today = Local::now().date_naive();
    if local.date_naive() == today {
        format!("Today, {}", local.format("%H:%M"))
    } else {
        local.format("%b %-d, %H:%M").to_string()
    }
}

/// Format a concise "Saved at HH:MM" or "Saved Dec 26, 21:30" phrase for the header.
pub fn saved_phrase(ts: DateTime<Utc>) -> String {
    let local = ts.with_timezone(&Local);
    let today = Local::now().date_naive();
    if local.date_naive() == today {
        format!("Saved at {}", local.format("%H:%M"))
    } else {
        format!("Saved {}", local.format("%b %-d, %H:%M"))
    }
}

/// Human-friendly workspace heading sitting above a preview card
/// (`Workspace 1`, `Special · minimized`, `Workspace chat`).
pub fn workspace_heading(id: i32, name: &str) -> String {
    if id <= 0 && (name == "special" || name.starts_with("special:")) {
        let suffix = name.strip_prefix("special:").unwrap_or("").trim();
        if suffix.is_empty() {
            "Special".into()
        } else {
            format!("Special · {suffix}")
        }
    } else if id > 0 {
        format!("Workspace {id}")
    } else if !name.is_empty() {
        format!("Workspace {name}")
    } else {
        "Workspace".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responsive_grid_fills_reference_width_in_three_columns() {
        // Reference viewport ~1060px -> minus 228px sidebar & 48px padding = ~784px
        let (cols, w) = responsive_grid(784.0, 6, 16.0);
        assert_eq!(cols, 3);
        assert_eq!(w, 250.0);
        // 3 * 250 + 2 * 16 = 782px (fits cleanly within 784px with ~2px tolerance)
        assert!(w * 3.0 + 32.0 <= 784.0);

        // Narrow window collapses cleanly to 2 or 1 columns
        let (cols_narrow, _) = responsive_grid(440.0, 6, 16.0);
        assert_eq!(cols_narrow, 2);
        let (cols_min, _) = responsive_grid(260.0, 6, 16.0);
        assert_eq!(cols_min, 1);
    }

    #[test]
    fn workspace_heading_formats_regular_and_special_workspaces() {
        assert_eq!(workspace_heading(1, "1"), "Workspace 1");
        assert_eq!(workspace_heading(5, "5"), "Workspace 5");
        assert_eq!(
            workspace_heading(0, "special:minimized"),
            "Special · minimized"
        );
        assert_eq!(workspace_heading(-98, "special:magic"), "Special · magic");
    }

    #[test]
    fn friendly_names_preserve_saved_and_format_auto_layouts() {
        let now = Utc::now();
        assert_eq!(friendly_layout_name("last", now), "Latest autosave");
        assert_eq!(friendly_layout_name("previous", now), "Previous session");
        assert_eq!(friendly_layout_name("profile-DP-2_eDP-1", now), "DP-2 + eDP-1");
        assert_eq!(friendly_layout_name("tile-test", now), "tile-test");
        assert!(friendly_layout_name("last-1", now).starts_with("Today, "));
    }
}
