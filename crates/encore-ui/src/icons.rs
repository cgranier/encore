//! App visual resolution: real XDG `.desktop` icons (SVG/PNG) and display
//! names, with Nerd Font glyphs and theme category colors as a crisp fallback.

use crate::theme::Theme;
use encore::browser::BrowserWindow;
use encore::model::WindowEntry;
use gpui::Rgba;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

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

/// Resolved visual metadata for a window or class.
#[derive(Debug, Clone)]
pub struct ResolvedApp {
    pub icon_path: Option<PathBuf>,
    pub display_name: Option<String>,
    pub visual: AppVisual,
}

impl ResolvedApp {
    /// Short human-friendly label for a minimap tile, preferring the app's
    /// `.desktop` `Name=` (e.g. `mNotes Hub`, `Herdr`, `X`, `Foot`).
    pub fn short_label(&self, w: &WindowEntry) -> String {
        if let Some(name) = &self.display_name {
            if !name.is_empty() {
                return name.clone();
            }
        }
        short_label(w)
    }
}

#[derive(Debug, Clone)]
struct DesktopMeta {
    name: Option<String>,
    icon_path: Option<PathBuf>,
}

/// Cached index of XDG `.desktop` entries and their resolved icon paths.
#[derive(Debug, Default, Clone)]
pub struct IconCatalog {
    by_key: HashMap<String, DesktopMeta>,
    by_url: HashMap<String, DesktopMeta>,
}

impl IconCatalog {
    /// Scan standard XDG `.desktop` and icon directories once. User entries
    /// (`~/.local/share/...`) take precedence over system ones (`/usr/share/...`),
    /// so Omarchy's theme-matched SVGs in `~/.local/share/icons/hicolor/` win.
    pub fn load() -> Self {
        let app_dirs = xdg_app_dirs();
        let icon_roots = xdg_icon_roots();
        Self::load_from(&app_dirs, &icon_roots)
    }

    pub fn load_from(app_dirs: &[PathBuf], icon_roots: &[PathBuf]) -> Self {
        let mut catalog = Self::default();
        let mut icon_cache: HashMap<String, Option<PathBuf>> = HashMap::new();

        for dir in app_dirs {
            let Ok(entries) = fs::read_dir(dir) else {
                continue;
            };
            let mut paths: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("desktop"))
                .collect();
            paths.sort();

            for path in paths {
                let Ok(text) = fs::read_to_string(&path) else {
                    continue;
                };
                let parsed = parse_desktop_entry(&text);
                if parsed.name.is_none() && parsed.icon.is_none() {
                    continue;
                }
                let icon_path = parsed.icon.as_deref().and_then(|icon_name| {
                    icon_cache
                        .entry(icon_name.to_string())
                        .or_insert_with(|| resolve_icon_path(icon_name, icon_roots))
                        .clone()
                });
                let meta = DesktopMeta {
                    name: parsed.name.clone(),
                    icon_path,
                };
                // Key by StartupWMClass (most accurate for web apps and custom apps).
                for wm in &parsed.wm_classes {
                    catalog.insert_key(wm, &meta);
                }
                // Key by desktop file stem (e.g. `folio`, `foot`, `google-chrome`).
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    catalog.insert_key(stem, &meta);
                }
                // Key by normalized webapp URL if `Exec=` launches one.
                if let Some(url) = &parsed.webapp_url {
                    let norm = normalize_url(url);
                    if !norm.is_empty() {
                        catalog.by_url.entry(norm).or_insert_with(|| meta.clone());
                    }
                }
            }
        }

        catalog
    }

    fn insert_key(&mut self, key: &str, meta: &DesktopMeta) {
        let low = key.trim().to_ascii_lowercase();
        if low.is_empty() {
            return;
        }
        match self.by_key.get_mut(&low) {
            None => {
                self.by_key.insert(low, meta.clone());
            }
            Some(existing) => {
                // Keep higher-priority entry, but fill any missing field.
                if existing.icon_path.is_none() && meta.icon_path.is_some() {
                    existing.icon_path = meta.icon_path.clone();
                }
                if existing.name.is_none() && meta.name.is_some() {
                    existing.name = meta.name.clone();
                }
            }
        }
    }

    pub fn resolve_window(&self, w: &WindowEntry) -> ResolvedApp {
        let visual = for_window(w);
        let meta = self
            .lookup_key(&w.class)
            .or_else(|| self.lookup_key(&w.initial_class))
            .or_else(|| {
                w.launch
                    .desktop
                    .as_ref()
                    .and_then(|d| d.id.as_deref())
                    .and_then(|id| self.lookup_key(id))
            })
            .or_else(|| {
                if let Some(BrowserWindow::WebApp { url, .. }) = &w.launch.browser {
                    self.by_url.get(&normalize_url(url))
                } else {
                    None
                }
            })
            .or_else(|| {
                w.launch
                    .argv
                    .first()
                    .and_then(|a| Path::new(a).file_name())
                    .and_then(|s| s.to_str())
                    .and_then(|bin| self.lookup_key(bin))
            });

        ResolvedApp {
            icon_path: meta.and_then(|m| m.icon_path.clone()),
            display_name: meta.and_then(|m| m.name.clone()),
            visual,
        }
    }

    pub fn resolve_class(&self, class: &str) -> ResolvedApp {
        let visual = for_class(class);
        let meta = self.lookup_key(class);
        ResolvedApp {
            icon_path: meta.and_then(|m| m.icon_path.clone()),
            display_name: meta.and_then(|m| m.name.clone()),
            visual,
        }
    }

    fn lookup_key(&self, key: &str) -> Option<&DesktopMeta> {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return None;
        }
        let low = trimmed.to_ascii_lowercase();
        if let Some(m) = self.by_key.get(&low) {
            return Some(m);
        }
        // Try without `.desktop` suffix or reverse-DNS prefix (e.g. `dev.zed.Zed` -> `zed`).
        if let Some(stripped) = low.strip_suffix(".desktop") {
            if let Some(m) = self.by_key.get(stripped) {
                return Some(m);
            }
        }
        if let Some(last) = low.rsplit('.').next() {
            if last != low {
                if let Some(m) = self.by_key.get(last) {
                    return Some(m);
                }
            }
        }
        None
    }
}

#[derive(Default)]
struct ParsedDesktop {
    name: Option<String>,
    icon: Option<String>,
    wm_classes: Vec<String>,
    webapp_url: Option<String>,
}

fn parse_desktop_entry(text: &str) -> ParsedDesktop {
    let mut out = ParsedDesktop::default();
    let mut in_main = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_main = line == "[Desktop Entry]";
            continue;
        }
        if !in_main {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let k = k.trim();
        let v = v.trim();
        if v.is_empty() {
            continue;
        }
        match k {
            "Name" if out.name.is_none() => out.name = Some(v.to_string()),
            "Icon" if out.icon.is_none() => out.icon = Some(v.to_string()),
            "StartupWMClass" => {
                if !out.wm_classes.iter().any(|c| c.eq_ignore_ascii_case(v)) {
                    out.wm_classes.push(v.to_string());
                }
            }
            "Exec" if out.webapp_url.is_none() => {
                if let Some(url) = extract_url_from_exec(v) {
                    out.webapp_url = Some(url);
                }
            }
            _ => {}
        }
    }
    out
}

fn extract_url_from_exec(exec: &str) -> Option<String> {
    for tok in exec.split_whitespace() {
        let cleaned = tok.trim_matches(|c| c == '"' || c == '\'');
        if let Some(url) = cleaned.strip_prefix("--app=") {
            if url.starts_with("http://") || url.starts_with("https://") {
                return Some(url.to_string());
            }
        } else if cleaned.starts_with("http://") || cleaned.starts_with("https://") {
            return Some(cleaned.to_string());
        }
    }
    None
}

fn normalize_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_ascii_lowercase()
}

fn xdg_app_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")));
    if let Some(home) = &data_home {
        dirs.push(home.join("applications"));
        dirs.push(home.join("flatpak/exports/share/applications"));
    }
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".to_string());
    for part in data_dirs.split(':').filter(|s| !s.is_empty()) {
        let p = PathBuf::from(part).join("applications");
        if !dirs.contains(&p) {
            dirs.push(p);
        }
    }
    let sys_flatpak = PathBuf::from("/var/lib/flatpak/exports/share/applications");
    if !dirs.contains(&sys_flatpak) {
        dirs.push(sys_flatpak);
    }
    dirs
}

fn xdg_icon_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")));
    if let Some(home) = &data_home {
        roots.push(home.join("icons"));
        roots.push(home.join("flatpak/exports/share/icons"));
    }
    let data_dirs = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".to_string());
    for part in data_dirs.split(':').filter(|s| !s.is_empty()) {
        let p = PathBuf::from(part).join("icons");
        if !roots.contains(&p) {
            roots.push(p);
        }
    }
    let sys_flatpak = PathBuf::from("/var/lib/flatpak/exports/share/icons");
    if !roots.contains(&sys_flatpak) {
        roots.push(sys_flatpak);
    }
    roots
}

/// Resolve an XDG `Icon=` name (or absolute path) to an existing SVG/PNG file.
pub fn resolve_icon_path(icon: &str, icon_roots: &[PathBuf]) -> Option<PathBuf> {
    let trimmed = icon.trim();
    if trimmed.is_empty() {
        return None;
    }
    let direct = Path::new(trimmed);
    if direct.is_absolute() {
        return direct.is_file().then(|| direct.to_path_buf());
    }
    // Strip an explicit image extension if a `.desktop` wrote `Icon=foo.png`.
    let stem = trimmed
        .strip_suffix(".svg")
        .or_else(|| trimmed.strip_suffix(".png"))
        .unwrap_or(trimmed);

    const SUBDIRS: &[(&str, &str)] = &[
        ("hicolor/scalable/apps", "svg"),
        ("hicolor/256x256/apps", "png"),
        ("hicolor/512x512/apps", "png"),
        ("hicolor/128x128/apps", "png"),
        ("hicolor/96x96/apps", "png"),
        ("hicolor/64x64/apps", "png"),
        ("hicolor/48x48/apps", "png"),
    ];
    for root in icon_roots {
        for &(sub, ext) in SUBDIRS {
            let cand = root.join(sub).join(format!("{stem}.{ext}"));
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    for ext in ["svg", "png"] {
        let pix = PathBuf::from("/usr/share/pixmaps").join(format!("{stem}.{ext}"));
        if pix.is_file() {
            return Some(pix);
        }
    }
    None
}

/// Fallback Nerd Font icon and category for a saved window entry.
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

/// Fallback Nerd Font icon and category from a window class alone.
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
        "𝕏"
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

/// Short human-friendly fallback label for a minimap tile when no `.desktop`
/// `Name=` is found.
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
        assert_eq!(for_class("chrome-x.com__-Default").icon, "𝕏");
        assert_eq!(for_class("folio").category, Category::Files);
        assert_eq!(for_class("dev.zed.Zed").category, Category::Editor);
    }

    #[test]
    fn resolves_desktop_name_and_xdg_icon() {
        let root = std::env::temp_dir().join(format!("encore-icons-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let apps = root.join("applications");
        let icons = root.join("icons");
        fs::create_dir_all(&apps).unwrap();
        fs::create_dir_all(icons.join("hicolor/256x256/apps")).unwrap();
        fs::create_dir_all(icons.join("hicolor/scalable/apps")).unwrap();

        let hub_png = icons.join("hicolor/256x256/apps/mnotes-hub.png");
        fs::write(&hub_png, b"png").unwrap();
        let x_svg = icons.join("hicolor/scalable/apps/x.svg");
        fs::write(&x_svg, b"<svg/>").unwrap();

        fs::write(
            apps.join("mNotes Hub.desktop"),
            "[Desktop Entry]\nName=mNotes Hub\nExec=omarchy-launch-webapp \"https://cortex.tail5bb8b.ts.net:8443/hub/\"\nIcon=mnotes-hub\nStartupWMClass=chrome-cortex.tail5bb8b.ts.net__hub_-Default\n",
        )
        .unwrap();
        fs::write(
            apps.join("X.desktop"),
            "[Desktop Entry]\nName=X\nExec=omarchy-launch-webapp https://x.com/\nIcon=x\nStartupWMClass=chrome-x.com__-Default\n",
        )
        .unwrap();

        let catalog = IconCatalog::load_from(&[apps], &[icons]);
        let hub = WindowEntry {
            class: "chrome-cortex.tail5bb8b.ts.net__hub_-Default".into(),
            ..Default::default()
        };
        let resolved_hub = catalog.resolve_window(&hub);
        assert_eq!(resolved_hub.display_name.as_deref(), Some("mNotes Hub"));
        assert_eq!(resolved_hub.icon_path.as_deref(), Some(hub_png.as_path()));
        assert_eq!(resolved_hub.short_label(&hub), "mNotes Hub");

        let x = WindowEntry {
            class: "chrome-x.com__-Default".into(),
            ..Default::default()
        };
        let resolved_x = catalog.resolve_window(&x);
        assert_eq!(resolved_x.display_name.as_deref(), Some("X"));
        assert_eq!(resolved_x.icon_path.as_deref(), Some(x_svg.as_path()));

        let _ = fs::remove_dir_all(&root);
    }
}
