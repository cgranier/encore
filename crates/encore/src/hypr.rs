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
            // Lua's `\ddd` reads up to three digits, so always write three:
            // `\1` followed by a literal `2` would otherwise decode as `\12`.
            c if (c as u32) < 0x20 || c == '\x7f' => out.push_str(&format!("\\{:03}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Evaluate Lua inside Hyprland (0.56+ routes IPC through its Lua API).
///
/// On 0.56.2 a successful eval replies `ok` whatever the code returns, and a
/// Lua error (syntax error, `error(...)`) replies `error: <message>`. A failed
/// dispatch is *not* a Lua error: `hl.dispatch` returns `{ ok = false, error
/// = ... }` and the eval still replies `ok`. Use [`dispatch`] for dispatchers.
pub fn eval(code: &str) -> Result<String> {
    let reply = request(&format!("eval {code}"))?;
    let trimmed = reply.trim();
    if trimmed.starts_with("error") {
        Err(anyhow!("hyprland: {trimmed}"))
    } else if trimmed.is_empty() {
        Err(anyhow!("hyprland: empty reply to eval"))
    } else {
        Ok(reply)
    }
}

/// Lua that runs `dispatcher` (an `hl.dsp...` expression) and raises a Lua
/// error when the dispatch reports failure, so that `eval` sees it.
fn dispatch_lua(dispatcher: &str) -> String {
    format!(
        "local r = hl.dispatch({dispatcher}) \
         if type(r) == \"table\" and r.ok == false then error(tostring(r.error or \"dispatch failed\"), 0) end"
    )
}

/// Run a dispatcher expression and fail if Hyprland reports that it failed.
pub fn dispatch(dispatcher: &str) -> Result<()> {
    eval(&dispatch_lua(dispatcher))?;
    Ok(())
}

/// The `exec` argument with inline rules, e.g. `[workspace 3 silent; float] kitty`.
pub fn exec_arg(rules: &str, cmd: &str) -> String {
    if rules.is_empty() { cmd.to_string() } else { format!("[{rules}] {cmd}") }
}

/// Launch a command through the `exec` dispatcher with inline window rules,
/// e.g. `exec_with_rules("workspace 3 silent; float", "kitty")`.
///
/// Fails if Hyprland could not parse the rules or start the process; it says
/// nothing about whether a window appears later.
pub fn exec_with_rules(rules: &str, cmd: &str) -> Result<()> {
    dispatch(&format!("hl.dsp.exec_cmd({})", lua_string(&exec_arg(rules, cmd))))
}

/// Lua that moves the window at `address` to `workspace` (a workspace
/// selector such as `3`, `name:chat` or `special:magic`) without following it.
/// The window is resolved first: given a selector that matches nothing, the
/// move dispatcher falls back to the focused window.
fn move_silent_lua(address: &str, workspace: &str) -> String {
    let sel = lua_string(&format!("address:{address}"));
    let missing = lua_string(&format!("window {address} is gone"));
    format!(
        "local w = hl.get_window({sel}) if w == nil then error({missing}, 0) end {}",
        dispatch_lua(&format!(
            "hl.dsp.window.move({{ workspace = {}, follow = false, window = w }})",
            lua_string(workspace)
        ))
    )
}

/// Move a window to a workspace silently (no focus or workspace change).
pub fn move_to_workspace_silent(address: &str, workspace: &str) -> Result<()> {
    if !address.starts_with("0x") || !address[2..].chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(anyhow!("not a window address: {address}"));
    }
    eval(&move_silent_lua(address, workspace))?;
    Ok(())
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceRef {
    pub id: i32,
    pub name: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Decode a Lua short string literal (the subset `lua_string` emits).
    fn lua_decode(lit: &str) -> String {
        let inner = lit.strip_prefix('"').and_then(|s| s.strip_suffix('"')).expect("quoted");
        let mut out = String::new();
        let mut chars = inner.chars().peekable();
        while let Some(c) = chars.next() {
            if c != '\\' {
                assert_ne!(c, '"', "unescaped quote in {lit}");
                out.push(c);
                continue;
            }
            match chars.next().expect("dangling backslash") {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                d if d.is_ascii_digit() => {
                    // Lua reads up to three decimal digits.
                    let mut n = d.to_digit(10).unwrap();
                    for _ in 0..2 {
                        match chars.peek() {
                            Some(d) if d.is_ascii_digit() => {
                                n = n * 10 + d.to_digit(10).unwrap();
                                chars.next();
                            }
                            _ => break,
                        }
                    }
                    out.push(char::from_u32(n).unwrap());
                }
                other => panic!("unexpected escape \\{other}"),
            }
        }
        out
    }

    #[test]
    fn lua_string_plain() {
        assert_eq!(lua_string("kitty"), "\"kitty\"");
        assert_eq!(lua_string(""), "\"\"");
    }

    #[test]
    fn lua_string_quotes_and_backslashes() {
        assert_eq!(lua_string(r#"a"b\c"#), r#""a\"b\\c""#);
        assert_eq!(lua_string("it's"), "\"it's\"");
    }

    #[test]
    fn lua_string_control_followed_by_digit() {
        // Unpadded, "\x01" + "2" would be written `\12` and decode as '\x0c'.
        assert_eq!(lua_string("\x012"), "\"\\0012\"");
        assert_eq!(lua_string("\x1b[1m"), "\"\\027[1m\"");
        assert_eq!(lua_string("\0"), "\"\\000\"");
        assert_eq!(lua_string("\x7f9"), "\"\\1279\"");
    }

    #[test]
    fn lua_string_round_trips() {
        let samples = [
            "plain",
            "\x012\x02x\x1f9",
            "line\nbreak\r\ttab",
            "quote \" and \\ backslash",
            "unicode ✳ ünïcödé",
            "\x7f0\x00\x001",
            "cd '/tmp/a b' && exec foo --x=\"y\"",
        ];
        for s in samples {
            assert_eq!(lua_decode(&lua_string(s)), s, "round trip of {s:?}");
        }
        let all: String = (0u8..0x80).map(char::from).collect();
        assert_eq!(lua_decode(&lua_string(&all)), all);
    }

    #[test]
    fn exec_arg_with_and_without_rules() {
        assert_eq!(exec_arg("", "kitty"), "kitty");
        assert_eq!(exec_arg("workspace 3 silent; float", "kitty"), "[workspace 3 silent; float] kitty");
    }

    #[test]
    fn dispatch_checks_result() {
        let lua = dispatch_lua("hl.dsp.exec_cmd(\"kitty\")");
        assert!(lua.starts_with("local r = hl.dispatch(hl.dsp.exec_cmd(\"kitty\"))"));
        assert!(lua.contains("r.ok == false then error("));
    }

    #[test]
    fn move_resolves_window_first() {
        let lua = move_silent_lua("0x55ff00", "special:magic");
        assert!(lua.starts_with("local w = hl.get_window(\"address:0x55ff00\") if w == nil then error("));
        assert!(lua.contains("hl.dsp.window.move({ workspace = \"special:magic\", follow = false, window = w })"));
    }

    #[test]
    fn move_rejects_bad_address() {
        assert!(move_to_workspace_silent("main", "1").is_err());
        assert!(move_to_workspace_silent("0xzz", "1").is_err());
    }
}
