//! Layout storage under `$XDG_STATE_HOME/encore/layouts/<name>.json`.

use crate::model::Layout;
use anyhow::{anyhow, Context, Result};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

/// Name of the layout the watcher keeps current. Login restore uses it.
pub const AUTO: &str = "last";

pub fn state_dir() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("encore")
}

pub fn layouts_dir() -> PathBuf {
    state_dir().join("layouts")
}

fn validate(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 64
        || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(anyhow!(
            "layout name `{name}` must be 1-64 characters of [A-Za-z0-9_-]"
        ));
    }
    Ok(())
}

pub fn path_for(name: &str) -> Result<PathBuf> {
    validate(name)?;
    Ok(layouts_dir().join(format!("{name}.json")))
}

pub fn save(layout: &Layout) -> Result<PathBuf> {
    let path = path_for(&layout.name)?;
    fs::create_dir_all(layouts_dir())?;
    let tmp = path.with_extension("json.tmp");
    // Launch commands can carry anything that was on an app's command line,
    // so keep layouts private to the user.
    fs::write(&tmp, serde_json::to_vec_pretty(layout)?)
        .with_context(|| format!("writing {}", tmp.display()))?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp, &path)?;
    Ok(path)
}

pub fn load(name: &str) -> Result<Layout> {
    let path = path_for(name)?;
    let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_slice(&bytes).with_context(|| format!("decoding {}", path.display()))
}

pub fn delete(name: &str) -> Result<()> {
    let path = path_for(name)?;
    fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))
}

/// All saved layouts, newest first.
pub fn list() -> Result<Vec<Layout>> {
    let dir = layouts_dir();
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(&dir) else { return Ok(out) };
    for entry in entries {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        match fs::read(&path).map_err(anyhow::Error::from).and_then(|b| Ok(serde_json::from_slice::<Layout>(&b)?)) {
            Ok(layout) => out.push(layout),
            Err(e) => eprintln!("encore: skipping {}: {e}", path.display()),
        }
    }
    out.sort_by(|a, b| b.saved_at.cmp(&a.saved_at));
    Ok(out)
}
