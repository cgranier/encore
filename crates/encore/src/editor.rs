//! IDE / Editor project-folder capture (Zed, VS Code, Cursor, VSCodium,
//! Windsurf, Neovide).
//!
//! When an editor is launched from an application menu instead of a terminal,
//! `/proc/<pid>/cmdline` carries no folder path — so reopening multiple editor
//! windows loses which project each window had open. This module matches each
//! live window title against the editor's recent/open workspace state:
//! - **Zed**: `~/.local/share/zed/db/0-stable/db.sqlite` (`workspaces.paths`)
//!   queried read-only via `sqlite3 -readonly`.
//! - **VS Code / Cursor / VSCodium / Windsurf**: `User/globalStorage/storage.json`
//!   (`windowsState.lastActiveWindow` + `windowsState.openedWindows`).
//! - **Neovide**: `/proc/<pid>/cwd` when no path argument was passed.

use crate::terminal::unwrap_program_name;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorKind {
    Zed,
    VsCode,
    VsCodeOss,
    Cursor,
    VsCodium,
    Windsurf,
    Neovide,
}

impl EditorKind {
    pub fn detect(class: &str, initial_class: &str, programs: &[&str]) -> Option<Self> {
        let mut names: Vec<String> = Vec::new();
        for s in [class, initial_class] {
            if !s.is_empty() {
                names.push(s.to_ascii_lowercase());
            }
        }
        for p in programs {
            let b = unwrap_program_name(p).to_ascii_lowercase();
            if !b.is_empty() {
                names.push(b);
            }
        }
        for n in &names {
            match n.as_str() {
                "dev.zed.zed" | "zed" | "zeditor" | "zed-editor" => return Some(Self::Zed),
                "cursor" => return Some(Self::Cursor),
                "codium" | "vscodium" => return Some(Self::VsCodium),
                "windsurf" => return Some(Self::Windsurf),
                "code-oss" => return Some(Self::VsCodeOss),
                "code" | "code-url-handler" | "visual studio code" => return Some(Self::VsCode),
                "neovide" => return Some(Self::Neovide),
                _ => {}
            }
        }
        None
    }

    fn vscode_config_dir_name(self) -> Option<&'static str> {
        match self {
            Self::VsCode => Some("Code"),
            Self::VsCodeOss => Some("Code - OSS"),
            Self::Cursor => Some("Cursor"),
            Self::VsCodium => Some("VSCodium"),
            Self::Windsurf => Some("Windsurf"),
            Self::Zed | Self::Neovide => None,
        }
    }
}

/// Decode a `file:///...` URI into a local filesystem path (percent-decoding
/// `%XX` UTF-8 sequences cleanly).
pub fn decode_file_uri(uri: &str) -> Option<String> {
    let raw = uri.strip_prefix("file://")?;
    let path_part = raw.strip_prefix("localhost").unwrap_or(raw);
    if !path_part.starts_with('/') {
        return None;
    }
    let bytes = path_part.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(byte) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

/// Extract open folder / `.code-workspace` paths from VS Code / Cursor /
/// VSCodium / Windsurf `User/globalStorage/storage.json`.
pub fn parse_vscode_storage(json: &str) -> Vec<String> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(json) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut push_window = |win: &serde_json::Value| {
        if let Some(folder) = win.get("folder").and_then(|v| v.as_str()) {
            if let Some(path) = decode_file_uri(folder) {
                if !out.contains(&path) {
                    out.push(path);
                }
            }
        }
        if let Some(ws) = win
            .get("workspaceIdentifier")
            .and_then(|w| w.get("configURIPath"))
            .and_then(|v| v.as_str())
        {
            if let Some(path) = decode_file_uri(ws) {
                if !out.contains(&path) {
                    out.push(path);
                }
            }
        }
    };
    if let Some(ws) = val.get("windowsState") {
        if let Some(last) = ws.get("lastActiveWindow") {
            push_window(last);
        }
        if let Some(opened) = ws.get("openedWindows").and_then(|v| v.as_array()) {
            for win in opened {
                push_window(win);
            }
        }
    }
    out
}

/// Load open project paths from a VS Code-family `storage.json`.
pub fn vscode_open_paths(kind: EditorKind) -> Vec<String> {
    let Some(dir_name) = kind.vscode_config_dir_name() else {
        return Vec::new();
    };
    let cfg_home = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
    let Some(cfg_home) = cfg_home else {
        return Vec::new();
    };
    let path = cfg_home
        .join(dir_name)
        .join("User")
        .join("globalStorage")
        .join("storage.json");
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    parse_vscode_storage(&text)
}

/// Query Zed's local SQLite DB (`0-stable`, `0-preview`, `0-nightly`) read-only
/// for recent local workspace paths (most recently used first).
pub fn zed_recent_paths() -> Vec<String> {
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share"))
        });
    let Some(data_home) = data_home else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for channel in ["0-stable", "0-preview", "0-nightly"] {
        let db = data_home.join("zed").join("db").join(channel).join("db.sqlite");
        if !db.exists() {
            continue;
        }
        let Ok(res) = Command::new("sqlite3")
            .arg("-readonly")
            .arg(&db)
            .arg("SELECT paths FROM workspaces WHERE remote_connection_id IS NULL AND paths IS NOT NULL AND paths != '' ORDER BY timestamp DESC LIMIT 60;")
            .output()
        else {
            continue;
        };
        if !res.status.success() {
            continue;
        }
        let stdout = String::from_utf8_lossy(&res.stdout);
        for line in stdout.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('/') && !out.contains(&trimmed.to_string()) {
                out.push(trimmed.to_string());
            }
        }
    }
    out
}

/// Match an editor window title against candidate project paths (ordered most
/// recent / highest priority first).
///
/// Handles:
/// - Zed: `"encore — main.rs"`, `"encore — Zed"`, `"encore"`
/// - VS Code / Cursor: `"main.rs - encore - Visual Studio Code"`, `"encore - Cursor"`
/// - Workspace files: `"encore (Workspace) - Visual Studio Code"` matching `encore.code-workspace`
pub fn match_project_for_title(title: &str, candidates: &[String]) -> Option<String> {
    let trimmed = title.trim();
    if trimmed.is_empty()
        || matches!(
            trimmed.to_ascii_lowercase().as_str(),
            "empty project" | "zed" | "visual studio code" | "cursor" | "vscodium" | "windsurf"
        )
    {
        return None;
    }
    // Split title into human segments on em-dash (` — `) and hyphen (` - `).
    let segments: Vec<String> = trimmed
        .split(" — ")
        .flat_map(|s| s.split(" - "))
        .map(|s| {
            s.trim()
                .trim_end_matches(" (Workspace)")
                .trim_start_matches('●')
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|s| !s.is_empty())
        .collect();
    if segments.is_empty() {
        return None;
    }

    for path in candidates {
        let p = Path::new(path);
        let base = p
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.strip_suffix(".code-workspace").unwrap_or(n))
            .map(|n| n.to_ascii_lowercase());
        if let Some(b) = base.filter(|b| !b.is_empty()) {
            if segments.iter().any(|seg| seg == &b) {
                return Some(path.clone());
            }
        }
    }
    None
}

/// Whether `argv` already specifies a positional folder/file path argument.
pub fn argv_has_path_arg(argv: &[String]) -> bool {
    argv.iter().skip(1).any(|a| {
        !a.starts_with('-')
            && !a.is_empty()
            && (a.starts_with('/') || a.starts_with("./") || a.starts_with("../") || Path::new(a).exists())
    })
}

/// Clean a recorded Zed `argv`: replaces the internal GUI binary
/// (`/usr/lib/zed/zed-editor`) with the CLI launcher (`zeditor`) and strips
/// ephemeral `zed-cli:///tmp/.../socket` hand-off arguments that are dead on
/// subsequent launches.
pub fn clean_zed_argv(argv: &[String]) -> Vec<String> {
    let Some((first, rest)) = argv.split_first() else {
        return Vec::new();
    };
    let exe = if unwrap_program_name(first) == "zed-editor" {
        "zeditor".to_string()
    } else {
        first.clone()
    };
    let mut out = vec![exe];
    for a in rest {
        if a.starts_with("zed-cli://") {
            continue;
        }
        out.push(a.clone());
    }
    out
}

/// Build an editor launch command targeting `project_path` (used for both
/// primary argv enrichment and per-window `new_window` commands when multiple
/// editor windows are open on different projects).
pub fn launch_argv_for_project(
    kind: EditorKind,
    recorded_argv: &[String],
    project_path: &str,
    as_new_window: bool,
) -> Vec<String> {
    let exe = match kind {
        EditorKind::Zed => {
            let rec = recorded_argv.first().map(String::as_str).unwrap_or("");
            if rec.is_empty() || unwrap_program_name(rec) == "zed-editor" {
                "zeditor".into()
            } else {
                rec.to_string()
            }
        }
        _ => recorded_argv
            .first()
            .cloned()
            .unwrap_or_else(|| match kind {
                EditorKind::Zed => "zeditor".into(),
                EditorKind::VsCode => "code".into(),
                EditorKind::VsCodeOss => "code-oss".into(),
                EditorKind::Cursor => "cursor".into(),
                EditorKind::VsCodium => "codium".into(),
                EditorKind::Windsurf => "windsurf".into(),
                EditorKind::Neovide => "neovide".into(),
            }),
    };
    let mut out = vec![exe];
    match kind {
        EditorKind::Zed => {
            if as_new_window {
                out.push("--new".into());
            }
            out.push(project_path.to_string());
        }
        EditorKind::VsCode
        | EditorKind::VsCodeOss
        | EditorKind::Cursor
        | EditorKind::VsCodium
        | EditorKind::Windsurf => {
            out.push("--new-window".into());
            out.push(project_path.to_string());
        }
        EditorKind::Neovide => {
            out.push("--chdir".into());
            out.push(project_path.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_file_uris_with_spaces() {
        assert_eq!(
            decode_file_uri("file:///home/u/My%20Projects/encore").as_deref(),
            Some("/home/u/My Projects/encore")
        );
        assert_eq!(decode_file_uri("vscode-remote://ssh/foo"), None);
    }

    #[test]
    fn parses_vscode_storage_folders_and_workspaces() {
        let json = r#"{
            "windowsState": {
                "lastActiveWindow": {
                    "folder": "file:///home/u/Work/encore"
                },
                "openedWindows": [
                    { "folder": "file:///home/u/Work/api%20server" },
                    { "workspaceIdentifier": { "configURIPath": "file:///home/u/Work/mono.code-workspace" } }
                ]
            }
        }"#;
        let paths = parse_vscode_storage(json);
        assert_eq!(
            paths,
            vec![
                "/home/u/Work/encore",
                "/home/u/Work/api server",
                "/home/u/Work/mono.code-workspace"
            ]
        );
    }

    #[test]
    fn matches_zed_and_vscode_titles_to_projects() {
        let cands = vec![
            "/home/u/Work/encore".to_string(),
            "/home/u/Work/mono.code-workspace".to_string(),
            "/home/u/Projects/arcade".to_string(),
        ];
        assert_eq!(
            match_project_for_title("encore — main.rs", &cands).as_deref(),
            Some("/home/u/Work/encore")
        );
        assert_eq!(
            match_project_for_title("● main.rs - encore - Visual Studio Code", &cands).as_deref(),
            Some("/home/u/Work/encore")
        );
        assert_eq!(
            match_project_for_title("mono (Workspace) - Cursor", &cands).as_deref(),
            Some("/home/u/Work/mono.code-workspace")
        );
        assert_eq!(match_project_for_title("empty project", &cands), None);
    }

    #[test]
    fn builds_project_launch_commands() {
        assert_eq!(
            launch_argv_for_project(
                EditorKind::Zed,
                &["/usr/lib/zed/zed-editor".into(), "zed-cli:///tmp/foo/socket".into()],
                "/home/u/encore",
                true
            ),
            vec!["zeditor", "--new", "/home/u/encore"]
        );
        assert_eq!(
            clean_zed_argv(&[
                "/usr/lib/zed/zed-editor".into(),
                "zed-cli:///tmp/foo/socket".into(),
            ]),
            vec!["zeditor"]
        );
        assert_eq!(
            launch_argv_for_project(EditorKind::Cursor, &["cursor".into()], "/home/u/encore", false),
            vec!["cursor", "--new-window", "/home/u/encore"]
        );
    }
}
