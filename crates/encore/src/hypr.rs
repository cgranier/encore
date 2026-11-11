//! Minimal Hyprland IPC client. Talks to the command socket (`.socket.sock`)
//! and the event socket (`.socket2.sock`) directly, so there is no dependency
//! on a wrapper crate that may lag behind Hyprland releases.

use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

fn socket_dir() -> Result<PathBuf> {
    let runtime = std::env::var("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR is not set")?;
    let sig = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
        .context("HYPRLAND_INSTANCE_SIGNATURE is not set; is Hyprland running?")?;
    Ok(PathBuf::from(runtime).join("hypr").join(sig))
}

/// Send one request to Hyprland's command socket and return the raw reply.
pub fn request(cmd: &str) -> Result<String> {
    let path = socket_dir()?.join(".socket.sock");
    let mut stream = UnixStream::connect(&path)
        .with_context(|| format!("connecting to {}", path.display()))?;
    stream.write_all(cmd.as_bytes())?;
    stream.flush()?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply)?;
    Ok(reply)
}

/// Send a `j/` request and decode the JSON reply.
pub fn request_json<T: for<'de> Deserialize<'de>>(cmd: &str) -> Result<T> {
    let raw = request(&format!("j/{cmd}"))?;
    serde_json::from_str(&raw).with_context(|| format!("decoding reply to `{cmd}`: {raw}"))
}

/// Quote a string as a Lua string literal.
pub fn lua_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\{}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Evaluate Lua inside Hyprland (0.56+ routes IPC through its Lua API) and
/// return the printed result. Errors come back as text starting with `error`.
pub fn eval(code: &str) -> Result<String> {
    let reply = request(&format!("eval {code}"))?;
    if reply.trim_start().starts_with("error") {
        Err(anyhow!("hyprland: {}", reply.trim()))
    } else {
        Ok(reply)
    }
}

/// Launch a command through the `exec` dispatcher with inline window rules,
/// e.g. `exec_with_rules("workspace 3 silent; float", "kitty")`.
pub fn exec_with_rules(rules: &str, cmd: &str) -> Result<()> {
    let arg = if rules.is_empty() { cmd.to_string() } else { format!("[{rules}] {cmd}") };
    eval(&format!("return hl.dispatch(hl.dsp.exec_cmd({}))", lua_string(&arg)))?;
    Ok(())
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRef {
    pub id: i32,
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Client {
    pub address: String,
    #[serde(default)]
    pub mapped: bool,
    #[serde(default)]
    pub hidden: bool,
    pub at: [i32; 2],
    pub size: [i32; 2],
    pub workspace: WorkspaceRef,
    #[serde(default)]
    pub floating: bool,
    pub monitor: i32,
    #[serde(default)]
    pub class: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub initial_class: String,
    #[serde(default)]
    pub initial_title: String,
    pub pid: i32,
    #[serde(default)]
    pub xwayland: bool,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub fullscreen: i32,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Monitor {
    pub id: i32,
    pub name: String,
    pub width: i32,
    pub height: i32,
    pub x: i32,
    pub y: i32,
    pub scale: f32,
    pub transform: i32,
    pub active_workspace: WorkspaceRef,
}

pub fn clients() -> Result<Vec<Client>> {
    request_json("clients")
}

pub fn monitors() -> Result<Vec<Monitor>> {
    request_json("monitors")
}

/// One line from the event socket, split into `name` and the raw payload.
#[derive(Debug, Clone)]
pub struct Event {
    pub name: String,
    pub data: String,
}

/// Name of the synthetic event yielded when no real event arrived within
/// the tick interval. Lets callers run timers without a second thread.
pub const TICK: &str = "_tick";

/// Stream events from `.socket2.sock`. Ends when Hyprland exits.
pub struct Events {
    reader: BufReader<UnixStream>,
    /// Bytes of a line that was cut short by a read timeout.
    pending: String,
}

impl Events {
    /// Connect and yield a `TICK` event whenever `tick` passes without data.
    pub fn connect(tick: std::time::Duration) -> Result<Self> {
        let path = socket_dir()?.join(".socket2.sock");
        let stream = UnixStream::connect(&path)
            .with_context(|| format!("connecting to {}", path.display()))?;
        stream.set_read_timeout(Some(tick))?;
        Ok(Self { reader: BufReader::new(stream), pending: String::new() })
    }
}

impl Iterator for Events {
    type Item = Result<Event>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.reader.read_line(&mut self.pending) {
            Ok(0) => None,
            Ok(_) => {
                let line = std::mem::take(&mut self.pending);
                let line = line.trim_end();
                let (name, data) = line.split_once(">>").unwrap_or((line, ""));
                Some(Ok(Event { name: name.to_string(), data: data.to_string() }))
            }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                Some(Ok(Event { name: TICK.to_string(), data: String::new() }))
            }
            Err(e) => Some(Err(e.into())),
        }
    }
}
