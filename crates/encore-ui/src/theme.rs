//! Colors from the active Omarchy theme, and following theme changes.
//!
//! Omarchy keeps the active theme under `~/.local/state/omarchy/current/`
//! and rewrites it when the theme is switched. The window reads
//! `theme/colors.toml` at start, on Refresh, and every [`POLL`] while it is
//! open, and repaints when the file's text changed. Polling one small file
//! is cheaper to carry than a file watcher dependency, and also notices a
//! switch made by replacing the directory or a symlink to it.

use crate::text_input::InputColors;
use gpui::{rgb, Rgba};
use std::path::PathBuf;
use std::time::Duration;

/// How often the theme file is checked.
pub const POLL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Theme {
    pub bg: Rgba,
    pub bg_dark: Rgba,
    pub bg_light: Rgba,
    pub fg: Rgba,
    pub fg_dim: Rgba,
    pub fg_bright: Rgba,
    pub accent: Rgba,
    pub muted: Rgba,
    pub selection: Rgba,
    pub green: Rgba,
    pub red: Rgba,
    pub yellow: Rgba,
}

fn hex(v: &str) -> Option<Rgba> {
    let h = v.trim_start_matches('#');
    if h.len() != 6 {
        return None;
    }
    u32::from_str_radix(h, 16).ok().map(rgb)
}

fn colors_file() -> PathBuf {
    let state = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_default()
                .join(".local/state")
        });
    state.join("omarchy/current/theme/colors.toml")
}

/// The text of the active theme's `colors.toml`, if it can be read.
pub fn read_source() -> Option<String> {
    std::fs::read_to_string(colors_file()).ok()
}

fn srgb_channel(c: f32) -> f32 {
    if c <= 0.03928 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn rel_luminance(c: Rgba) -> f32 {
    0.2126 * srgb_channel(c.r) + 0.7152 * srgb_channel(c.g) + 0.0722 * srgb_channel(c.b)
}

/// WCAG 2.1 contrast ratio between two opaque colors (1.0 ..= 21.0).
pub fn contrast_ratio(a: Rgba, b: Rgba) -> f32 {
    let la = rel_luminance(a);
    let lb = rel_luminance(b);
    let (hi, lo) = if la > lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

fn blend_opaque(a: Rgba, b: Rgba, t: f32) -> Rgba {
    let t = t.clamp(0.0, 1.0);
    Rgba {
        r: a.r + (b.r - a.r) * t,
        g: a.g + (b.g - a.g) * t,
        b: a.b + (b.b - a.b) * t,
        a: 1.0,
    }
}

/// Lift `fg_dim` along the theme's foreground ramp (falling back to black/white
/// if even `fg`/`fg_bright` are low-contrast) until it meets `min_ratio`
/// against every card/panel surface AND a `0.16`-tinted pill over `bg_dark`.
fn ensure_dim_contrast(
    fg_dim: Rgba,
    fg: Rgba,
    fg_bright: Rgba,
    bg: Rgba,
    bg_dark: Rgba,
    bg_light: Rgba,
    min_ratio: f32,
) -> Rgba {
    let worst = |c: Rgba| -> f32 {
        let pill_bg = blend_opaque(bg_dark, c, 0.16);
        contrast_ratio(c, bg)
            .min(contrast_ratio(c, bg_dark))
            .min(contrast_ratio(c, bg_light))
            .min(contrast_ratio(c, pill_bg))
    };
    if worst(fg_dim) >= min_ratio {
        return fg_dim;
    }
    let avg_bg_lum = (rel_luminance(bg) + rel_luminance(bg_dark)) * 0.5;
    let fallback_pole = if avg_bg_lum > 0.45 {
        rgb(0x111111)
    } else {
        rgb(0xf2f2f2)
    };
    // Try blending toward `fg`, then `fg_bright`, then a high-contrast pole.
    for target in [fg, fg_bright, fallback_pole] {
        if worst(target) < min_ratio {
            continue;
        }
        let mut lo = 0.0f32;
        let mut hi = 1.0f32;
        for _ in 0..16 {
            let mid = (lo + hi) * 0.5;
            if worst(blend_opaque(fg_dim, target, mid)) >= min_ratio {
                hi = mid;
            } else {
                lo = mid;
            }
        }
        return blend_opaque(fg_dim, target, hi);
    }
    fallback_pole
}

impl Theme {
    /// Tokyo Night, the colors used without a theme file.
    pub fn fallback() -> Self {
        Self::from_table(&toml::Table::new())
    }

    /// The theme in a `colors.toml` text, missing keys taken from Tokyo
    /// Night. With no text, Tokyo Night. `None` for a text that does not
    /// parse (a file caught half-written during a theme switch), so that
    /// the colors in use are kept until the next look.
    pub fn from_source(source: Option<&str>) -> Option<Self> {
        let table = match source {
            None => toml::Table::new(),
            Some(s) => s.parse().ok()?,
        };
        Some(Self::from_table(&table))
    }

    fn from_table(table: &toml::Table) -> Self {
        let get = |key: &str, fallback: u32| {
            table
                .get(key)
                .and_then(|v| v.as_str())
                .and_then(hex)
                .unwrap_or(rgb(fallback))
        };
        let bg = get("background", 0x1a1b26);
        let bg_dark = get("dark_background", 0x13141c);
        let bg_light = get("lighter_background", 0x24283b);
        let fg = get("foreground", 0xa9b1d6);
        let fg_bright = get("bright_foreground", 0xc0caf5);
        let raw_dim = get("dark_foreground", 0x565f89);
        let fg_dim = ensure_dim_contrast(raw_dim, fg, fg_bright, bg, bg_dark, bg_light, 4.6);
        Self {
            bg,
            bg_dark,
            bg_light,
            fg,
            fg_dim,
            fg_bright,
            accent: get("accent", 0x7aa2f7),
            muted: get("muted", 0x414868),
            selection: get("selection", 0x292e42),
            green: get("green", 0x9ece6a),
            red: get("red", 0xf7768e),
            yellow: get("yellow", 0xe0af68),
        }
    }

    pub fn input_colors(&self) -> InputColors {
        InputColors {
            text: self.fg_bright,
            placeholder: self.fg_dim,
            cursor: self.accent,
            selection: self.selection,
        }
    }

    /// Translucent tint of `color` at `alpha` (0.0..=1.0), for soft pill
    /// backgrounds, category tiles, and hairline borders that adapt cleanly to
    /// both dark and light Omarchy themes.
    pub fn tint(&self, color: Rgba, alpha: f32) -> Rgba {
        Rgba { a: alpha, ..color }
    }

    /// Subtle hairline border color.
    pub fn hairline(&self) -> Rgba {
        self.tint(self.fg_dim, 0.28)
    }
}

/// Follows the theme file: [`Self::check`] returns the new theme when the
/// file's text has changed since the last one taken. A file that cannot be
/// read once a theme was taken keeps that theme: during a switch the file
/// may be missing for a moment.
#[derive(Debug, Default)]
pub struct ThemeWatch {
    seen: Option<Option<String>>,
}

impl ThemeWatch {
    pub fn check(&mut self, source: Option<String>) -> Option<Theme> {
        if self.seen.as_ref() == Some(&source) || (source.is_none() && self.seen.is_some()) {
            return None;
        }
        let theme = Theme::from_source(source.as_deref())?;
        self.seen = Some(source);
        Some(theme)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_come_from_the_file_with_fallbacks() {
        let t = Theme::from_source(Some("accent = \"#112233\"\nred = \"bad\"\n")).unwrap();
        assert_eq!(t.accent, rgb(0x112233));
        assert_eq!(t.red, rgb(0xf7768e));
        assert_eq!(t.bg, rgb(0x1a1b26));
        assert_eq!(Theme::from_source(None).unwrap().accent, rgb(0x7aa2f7));
        assert!(Theme::from_source(Some("accent = \"#1122")).is_none());
    }

    #[test]
    fn watch_reports_only_changes_and_skips_half_written_files() {
        let mut w = ThemeWatch::default();
        let a = Some("accent = \"#112233\"".to_string());
        let b = Some("accent = \"#445566\"".to_string());
        assert_eq!(w.check(a.clone()).unwrap().accent, rgb(0x112233));
        assert!(w.check(a.clone()).is_none());
        // Caught mid-write: ignored, and taken once it is whole.
        assert!(w.check(Some("accent = \"#44".into())).is_none());
        assert_eq!(w.check(b.clone()).unwrap().accent, rgb(0x445566));
        assert!(w.check(b.clone()).is_none());
        // Missing for a moment: the theme in use stays.
        assert!(w.check(None).is_none());
        assert!(w.check(b).is_none());
        // No file from the start: the defaults, once.
        let mut w = ThemeWatch::default();
        assert_eq!(w.check(None).unwrap().accent, rgb(0x7aa2f7));
        assert!(w.check(None).is_none());
        assert_eq!(w.check(a).unwrap().accent, rgb(0x112233));
    }

    #[test]
    fn dim_text_meets_wcag_aa_across_dark_and_light_themes() {
        let cases = [
            // Default Tokyo Night (dark_foreground #565f89 was ~2.8:1 on #24283b)
            "",
            // White theme where dark_foreground == background (1:1 before fix)
            "background = \"#ffffff\"\ndark_background = \"#f5f5f5\"\nlighter_background = \"#ececec\"\nforeground = \"#1f2328\"\nbright_foreground = \"#000000\"\ndark_foreground = \"#ffffff\"\n",
            // Light theme with faint grey dark_foreground
            "background = \"#f6f8fa\"\ndark_background = \"#eaeef2\"\nlighter_background = \"#ffffff\"\nforeground = \"#24292f\"\nbright_foreground = \"#000000\"\ndark_foreground = \"#afb8c1\"\n",
            // Gruvbox dark with very muted dark_foreground
            "background = \"#282828\"\ndark_background = \"#1d2021\"\nlighter_background = \"#3c3836\"\nforeground = \"#ebdbb2\"\nbright_foreground = \"#fbf1c7\"\ndark_foreground = \"#665c54\"\n",
        ];
        for src in cases {
            let t = Theme::from_source(Some(src)).unwrap();
            assert!(
                contrast_ratio(t.fg_dim, t.bg) >= 4.5,
                "fg_dim vs bg failed contrast: {}",
                contrast_ratio(t.fg_dim, t.bg)
            );
            assert!(
                contrast_ratio(t.fg_dim, t.bg_dark) >= 4.5,
                "fg_dim vs bg_dark failed contrast: {}",
                contrast_ratio(t.fg_dim, t.bg_dark)
            );
            assert!(
                contrast_ratio(t.fg_dim, t.bg_light) >= 4.5,
                "fg_dim vs bg_light failed contrast: {}",
                contrast_ratio(t.fg_dim, t.bg_light)
            );
        }
    }
}
