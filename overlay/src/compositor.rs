//! Asking the compositor which window has focus, and giving it back.
//!
//! Wayland has no common protocol for this, so each compositor is spoken to
//! over its own socket. Where there is none (KDE), text goes to whichever
//! window has focus.

use anyhow::{bail, ensure, Context, Result};
use serde_json::Value;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Window {
    /// The compositor's own handle, valid until the window closes.
    pub id:  String,
    /// Window class or app id; may be empty.
    pub app: String,
}

pub trait Compositor: Send + Sync {
    fn focused(&self) -> Result<Option<Window>>;
    fn exists(&self, id: &str) -> Result<bool>;
    /// Ask for focus. Returning `Ok` doesn't mean the window has it yet.
    fn focus(&self, id: &str) -> Result<()>;
}

/// What was focused when a session began.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Start {
    /// This desktop can't say.
    #[default]
    Unknown,
    /// Nothing was focused, or asking failed.
    NoWindow,
    Window(Window),
}

pub fn capture(desk: Option<&dyn Compositor>) -> Start {
    let Some(desk) = desk else { return Start::Unknown };
    let mut focused = desk.focused();
    // Focus may be on its way: a message or menu that had the keyboard is just
    // closing, for one.
    for _ in 0..5 {
        if !matches!(focused, Ok(None)) {
            break;
        }
        std::thread::sleep(Duration::from_millis(30));
        focused = desk.focused();
    }
    match focused {
        Ok(Some(w)) => Start::Window(w),
        Ok(None)    => Start::NoWindow,
        Err(e)      => {
            tracing::warn!("could not ask the compositor for the focused window: {e:#}");
            Start::NoWindow
        }
    }
}

/// The compositor this session runs under, if it is one we can talk to.
pub fn detect() -> Option<Arc<dyn Compositor>> {
    let var = |name| std::env::var(name).ok().filter(|v| !v.is_empty());
    let hyprland = || -> Option<Arc<dyn Compositor>> {
        let socket = PathBuf::from(var("XDG_RUNTIME_DIR")?)
            .join("hypr")
            .join(var("HYPRLAND_INSTANCE_SIGNATURE")?)
            .join(".socket.sock");
        socket.exists().then(|| Arc::new(Hyprland { socket }) as _)
    };
    let sway = || -> Option<Arc<dyn Compositor>> {
        let socket = PathBuf::from(var("SWAYSOCK")?);
        socket.exists().then(|| Arc::new(Sway { socket }) as _)
    };
    // One nested in the other leaves both variables set.
    if var("XDG_CURRENT_DESKTOP").is_some_and(|d| d.to_lowercase().contains("sway")) {
        sway().or_else(hyprland)
    } else {
        hyprland().or_else(sway)
    }
}

/// Short: this runs between a key press and its effect.
const TIMEOUT: Duration = Duration::from_millis(500);

fn connect(socket: &Path) -> Result<UnixStream> {
    let s = UnixStream::connect(socket).with_context(|| format!("could not connect to {}", socket.display()))?;
    s.set_read_timeout(Some(TIMEOUT))?;
    s.set_write_timeout(Some(TIMEOUT))?;
    Ok(s)
}

// ── Hyprland ──────────────────────────────────────────────────────────────────

pub struct Hyprland {
    socket: PathBuf,
}

impl Hyprland {
    fn request(&self, command: &str) -> Result<String> {
        let mut s = connect(&self.socket)?;
        s.write_all(command.as_bytes())?;
        let mut reply = Vec::new();
        s.read_to_end(&mut reply)?;
        Ok(String::from_utf8_lossy(&reply).into_owned())
    }
}

/// Hyprland answers `{}` when nothing has focus.
fn hyprland_window(json: &Value) -> Option<Window> {
    let id = json["address"].as_str().filter(|a| !a.is_empty() && *a != "0x0")?;
    Some(Window { id: id.into(), app: json["class"].as_str().unwrap_or_default().into() })
}

impl Compositor for Hyprland {
    fn focused(&self) -> Result<Option<Window>> {
        Ok(hyprland_window(&serde_json::from_str(&self.request("j/activewindow")?)?))
    }

    fn exists(&self, id: &str) -> Result<bool> {
        let clients: Value = serde_json::from_str(&self.request("j/clients")?)?;
        Ok(clients.as_array().context("unexpected reply from Hyprland")?.iter().any(|c| c["address"] == id))
    }

    fn focus(&self, id: &str) -> Result<()> {
        // Under a Lua config, Hyprland reads dispatches as Lua.
        for command in [
            format!("dispatch focuswindow address:{id}"),
            format!("dispatch hl.dsp.focus({{ window = \"address:{id}\" }})"),
        ] {
            if self.request(&command)?.trim() == "ok" {
                return Ok(());
            }
        }
        bail!("Hyprland refused to focus the window")
    }
}

// ── Sway ──────────────────────────────────────────────────────────────────────

pub struct Sway {
    socket: PathBuf,
}

const RUN_COMMAND: u32 = 0;
const GET_TREE:    u32 = 4;
const MAGIC:       &[u8] = b"i3-ipc";

impl Sway {
    fn request(&self, kind: u32, payload: &str) -> Result<Value> {
        let mut s = connect(&self.socket)?;
        let mut msg = MAGIC.to_vec();
        msg.extend((payload.len() as u32).to_ne_bytes());
        msg.extend(kind.to_ne_bytes());
        msg.extend(payload.as_bytes());
        s.write_all(&msg)?;
        let mut head = [0u8; 14];
        s.read_exact(&mut head)?;
        ensure!(&head[..6] == MAGIC, "unexpected reply from Sway");
        let len = u32::from_ne_bytes(head[6..10].try_into().expect("four bytes"));
        let mut body = vec![0u8; len as usize];
        s.read_exact(&mut body)?;
        Ok(serde_json::from_slice(&body)?)
    }
}

/// Depth-first search of the container tree, floating windows included.
fn sway_find<'a>(node: &'a Value, want: &dyn Fn(&Value) -> bool) -> Option<&'a Value> {
    if want(node) {
        return Some(node);
    }
    ["nodes", "floating_nodes"]
        .iter()
        .filter_map(|k| node[k].as_array())
        .flatten()
        .find_map(|n| sway_find(n, want))
}

/// `None` for a focused workspace or split, which isn't a window.
fn sway_focused(tree: &Value) -> Option<Window> {
    let node = sway_find(tree, &|n| n["focused"] == true)?;
    let app = node["app_id"].as_str().or_else(|| node["window_properties"]["class"].as_str());
    if app.is_none() && node["pid"].is_null() {
        return None;
    }
    Some(Window { id: node["id"].as_i64()?.to_string(), app: app.unwrap_or_default().into() })
}

fn sway_exists(tree: &Value, id: &str) -> bool {
    id.parse::<i64>().is_ok_and(|id| sway_find(tree, &|n| n["id"] == id).is_some())
}

impl Compositor for Sway {
    fn focused(&self) -> Result<Option<Window>> {
        Ok(sway_focused(&self.request(GET_TREE, "")?))
    }

    fn exists(&self, id: &str) -> Result<bool> {
        Ok(sway_exists(&self.request(GET_TREE, "")?, id))
    }

    fn focus(&self, id: &str) -> Result<()> {
        let reply = self.request(RUN_COMMAND, &format!("[con_id={id}] focus"))?;
        ensure!(reply[0]["success"] == true, "Sway refused to focus the window");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    // Recorded from Hyprland 0.55.4, title removed.
    const HYPRLAND: &str = r#"{
        "address": "0x623784cefb40", "mapped": true, "hidden": false, "visible": true, "acceptsInput": true,
        "at": [10, 66], "size": [2860, 1544], "workspace": { "id": 1, "name": "1" }, "floating": false,
        "monitor": 1, "class": "orca-ide", "title": "", "initialClass": "orca-ide", "initialTitle": "",
        "pid": 3884737, "xwayland": false, "pinned": false, "fullscreen": 0, "fullscreenClient": 0,
        "grouped": [], "tags": [], "swallowing": "0x0", "focusHistoryID": 0, "stableId": "180000d0" }"#;

    // Recorded from Sway 1.12, trimmed to the fields that matter.
    const SWAY: &str = r#"{"id":1,"type":"root","focused":false,"nodes":[
        {"id":2,"type":"output","name":"HEADLESS-1","focused":false,"nodes":[
          {"id":5,"type":"workspace","name":"1","focused":false,"nodes":[
            {"id":6,"type":"con","focused":false,"pid":100,"app_id":"foot","nodes":[],"floating_nodes":[]}],
           "floating_nodes":[
            {"id":9,"type":"floating_con","focused":true,"pid":101,"app_id":null,
             "window_properties":{"class":"XTerm","instance":"xterm"},"nodes":[],"floating_nodes":[]}]}]}],
        "floating_nodes":[]}"#;

    #[test]
    fn hyprland_reply() {
        let w = hyprland_window(&serde_json::from_str(HYPRLAND).unwrap()).unwrap();
        assert_eq!(w, Window { id: "0x623784cefb40".into(), app: "orca-ide".into() });
        assert_eq!(hyprland_window(&serde_json::json!({})), None);
    }

    #[test]
    fn sway_tree() {
        let tree: Value = serde_json::from_str(SWAY).unwrap();
        assert_eq!(sway_focused(&tree), Some(Window { id: "9".into(), app: "XTerm".into() }));
        assert!(sway_exists(&tree, "6"));
        assert!(!sway_exists(&tree, "7"));
    }

    #[test]
    fn an_empty_sway_workspace_is_not_a_window() {
        let tree = serde_json::json!({"id":1,"focused":false,"nodes":[{"id":5,"type":"workspace","focused":true}]});
        assert_eq!(sway_focused(&tree), None);
    }

    #[test]
    fn hyprland_focus_falls_back_to_lua() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("s");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            ["invalid dispatcher", "ok"].map(|reply| {
                let (mut s, _) = listener.accept().unwrap();
                let mut buf = [0u8; 256];
                let n = s.read(&mut buf).unwrap();
                s.write_all(reply.as_bytes()).unwrap();
                String::from_utf8_lossy(&buf[..n]).into_owned()
            })
        });
        Hyprland { socket }.focus("0xab").unwrap();
        assert_eq!(server.join().unwrap(), [
            "dispatch focuswindow address:0xab",
            "dispatch hl.dsp.focus({ window = \"address:0xab\" })",
        ]);
    }
}
