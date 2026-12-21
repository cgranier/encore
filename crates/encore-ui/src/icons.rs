//! App category classification and Nerd Font glyphs for window rows,
//! minimap tiles, and layout summaries.

use crate::theme::Theme;
use encore::browser::BrowserWindow;
use encore::model::WindowEntry;
use gpui::Rgba;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    Terminal,
    Browser,
    WebApp,
    Editor,
    Files,
    Media,
    App,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppVisual {
    pub icon: &'static str,
    pub category: Category,
}

impl AppVisual {
    pub fn color(self, t: Theme) -> Rgba {
        match self.category {
            Category::Terminal => t.green,
            Category::Browser | Category::WebApp => t.accent,
            Category::Editor => t.yellow,
            Category::Media => t.red,
            Category::Files | Category::App => t.fg,
        }
    }
}

/// Visual icon and category for a saved window entry.
pub fn for_window(w: &WindowEntry) -> AppVisual {
    if w.launch.terminal.is_some() {
        return AppVisual {
            icon: "",
            category: Category::Terminal,
        };
    }
    if let Some(b) = &w.launch.browser {
        return match b {
            BrowserWindow::Normal => AppVisual {
                icon: browser_icon(&w.class),
                category: Category::Browser,
            },
            BrowserWindow::WebApp { url, .. } => AppVisual {
                icon: webapp_icon(url, &w.class),
                category: Category::WebApp,
            },
            BrowserWindow::InstalledApp { .. } => AppVisual {
                icon: "󰖟",
                category: Category::WebApp,
            },
        };
    }
    for_class(&w.class)
}

/// Visual icon and category from a window class alone (used for live windows
/// and sidebar layout previews).
pub fn for_class(class: &str) -> AppVisual {
    let low = class.to_ascii_lowercase();
    if low.starts_with("chrome-") || low.starts_with("brave-") || low.starts_with("crx_") {
        return AppVisual {
            icon: webapp_icon("", class),
            category: Category::WebApp,
        };
    }
    if low.contains("chrome")
        || low.contains("chromium")
        || low.contains("brave")
        || low.contains("vivaldi")
        || low.contains("opera")
        || low.contains("edge")
        || low.contains("helium")
        || low.contains("firefox")
        || low.contains("librewolf")
        || low.contains("floorp")
        || low == "zen"
        || low.starts_with("zen-")
        || low.contains("qutebrowser")
        || low.contains("ladybird")
    {
        return AppVisual {
            icon: browser_icon(class),
            category: Category::Browser,
        };
    }
    if low.contains("foot")
        || low.contains("alacritty")
        || low.contains("kitty")
        || low.contains("ghostty")
        || low.contains("wezterm")
        || low.contains("herdr")
        || low.contains("konsole")
        || low.contains("ptyxis")
        || low.contains("contour")
        || low == "rio"
        || low.starts_with("tui.")
        || low.contains("terminal")
    {
        return AppVisual {
            icon: "",
            category: Category::Terminal,
        };
    }
    if low.contains("code")
        || low.contains("cursor")
        || low.contains("zed")
        || low.contains("neovim")
        || low.contains("nvim")
        || low.contains("sublime")
        || low.contains("obsidian")
        || low == "plain"
        || low == "omawrite"
        || low.contains("texteditor")
        || low.contains("libreoffice")
    {
        let icon = if low.contains("obsidian") {
            "󱞁"
        } else if low.contains("nvim") || low.contains("neovim") {
            ""
        } else {
            "󰨞"
        };
        return AppVisual {
            icon,
            category: Category::Editor,
        };
    }
    if low == "folio"
        || low.contains("nautilus")
        || low.contains("dolphin")
        || low.contains("thunar")
        || low.contains("nemo")
        || low.contains("pcmanfm")
    {
        return AppVisual {
            icon: "󰉋",
            category: Category::Files,
        };
    }
    if low.contains("steam") {
        return AppVisual {
            icon: "󰓓",
            category: Category::Media,
        };
    }
    if low.contains("spotify") || low.contains("music") || low.contains("audacity") {
        return AppVisual {
            icon: "󰎆",
            category: Category::Media,
        };
    }
    if low.contains("mpv")
        || low.contains("vlc")
        || low.contains("obs")
        || low.contains("omacut")
        || low.contains("omaview")
        || low.contains("kdenlive")
    {
        return AppVisual {
            icon: "󰕧",
            category: Category::Media,
        };
    }
    if low.contains("gimp")
        || low.contains("inkscape")
        || low.contains("krita")
        || low.contains("blender")
    {
        return AppVisual {
            icon: "󰏘",
            category: Category::Media,
        };
    }
    if low.contains("discord") {
        return AppVisual {
            icon: "󰙯",
            category: Category::WebApp,
        };
    }
    if low.contains("slack") {
        return AppVisual {
            icon: "󰒱",
            category: Category::WebApp,
        };
    }
    AppVisual {
        icon: "󰣆",
        category: Category::App,
    }
}

fn browser_icon(class: &str) -> &'static str {
    let low = class.to_ascii_lowercase();
    if low.contains("firefox") || low.contains("librewolf") || low == "zen" || low.starts_with("zen-")
    {
        "󰈹"
    } else if low.contains("chrome") || low.contains("chromium") {
        "󰊯"
    } else {
        "󰖟"
    }
}

fn webapp_icon(url: &str, class: &str) -> &'static str {
    let hay = format!("{} {}", url.to_ascii_lowercase(), class.to_ascii_lowercase());
    if hay.contains("github.com") {
        "󰊤"
    } else if hay.contains("x.com") || hay.contains("twitter.com") {
        "󰕄"
    } else if hay.contains("youtube.com") || hay.contains("youtu.be") {
        "󰗃"
    } else if hay.contains("discord.com") {
        "󰙯"
    } else if hay.contains("slack.com") {
        "󰒱"
    } else if hay.contains("spotify.com") {
        "󰓇"
    } else if hay.contains("mail.") || hay.contains("gmail") || hay.contains("hey.com") {
        "󰇮"
    } else if hay.contains("whatsapp") {
        "󰖣"
    } else if hay.contains("hub") || hay.contains("notes") {
        "󱞁"
    } else {
        "󰖟"
    }
}

/// Short human-friendly label for a minimap tile.
pub fn short_label(w: &WindowEntry) -> String {
    if let Some(BrowserWindow::WebApp { url, .. }) = &w.launch.browser {
        if let Some((_, rest)) = url.split_once("://") {
            let host = rest.split(['/', ':']).next().unwrap_or(rest);
            let host = host.strip_prefix("www.").unwrap_or(host);
            if let Some(first) = host.split('.').next() {
                if !first.is_empty() {
                    return first.to_string();
                }
            }
        }
    }
    if let Some(rest) = w.class.strip_prefix("chrome-") {
        return rest.split('.').next().unwrap_or(rest).to_string();
    }
    if let Some(last) = w.class.rsplit('.').next() {
        return last.to_string();
    }
    w.class.clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_common_apps() {
        assert_eq!(for_class("foot").category, Category::Terminal);
        assert_eq!(for_class("herdr-app").category, Category::Terminal);
        assert_eq!(for_class("google-chrome").category, Category::Browser);
        assert_eq!(for_class("chrome-x.com__-Default").icon, "󰕄");
        assert_eq!(for_class("folio").category, Category::Files);
        assert_eq!(for_class("dev.zed.Zed").category, Category::Editor);
    }
}
