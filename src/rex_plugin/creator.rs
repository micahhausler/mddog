//! What the plugin advertises to Rex, and the keys it types for a command.

use std::io::Write;

use serde_json::{Value, json};

use super::terminal::ready;
use super::{Block, lock};
use crate::term::{self, Key};
use crate::viewer::keys::{self, Bind, Cmd, Keymap};

const CREATOR: &str = "dev.mddog";
const TYPES: [&str; 2] = ["text/markdown", "text/x-markdown"];

pub(super) fn creators(map: &Keymap) -> Value {
    json!([{
        "name": CREATOR,
        "title": "mddog",
        "description": "Shows Markdown the way a browser renders it.",
        "flavors": [{
            "name": "markdown",
            "title": "Markdown",
            "description": "Shows a Markdown file and reloads it on save.",
            "ui": ["terminal"],
            "options_schema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {"path": {"type": "string", "description": "The Markdown file or folder to show, as an absolute path."}},
            },
            "open": [{"types": TYPES}],
        }],
        "api": api(map),
    }])
}

/// The block's methods, with an action for each command that has a key and the keys themselves. Rex only lists the
/// keys: it still sends each one to the viewer as input.
fn api(map: &Keymap) -> Value {
    let (mut actions, mut bound) = (Vec::new(), Vec::new());
    for (cmd, name) in keys::commands().filter(|&(cmd, _)| !cmd.preview() && map.binds(cmd).next().is_some()) {
        let what = keys::SECTIONS.iter().flat_map(|s| s.rows).find(|r| r.cmd == Some(cmd)).map_or("", |r| r.what);
        let mut action = json!({"name": name, "title": title(name), "description": what, "args": {"command": name}});
        if scrolls(cmd) {
            action["no_palette"] = json!(true);
        }
        if matches!(cmd, Cmd::LineDown | Cmd::LineUp) {
            action["repeats"] = json!(true);
        }
        actions.push(action);
        for b in map.binds(cmd) {
            // Rex has no name here for a sequence such as `gg`.
            if let Bind::One(key) = b
                && let Some(key) = rex_key(key)
            {
                bound.push(json!({"key": key, "action": name}));
            }
        }
    }
    json!({
        "methods": {
            "open": {
                "description": "Shows a Markdown file in the block.",
                "input_schema": {
                    "type": "object",
                    "properties": {"items": {"type": "array", "items": {"type": "object"}}, "index": {"type": "integer"}},
                },
                "output_schema": {"type": "object", "properties": {"declined": {"type": "boolean"}}},
            },
            "run": {
                "description": "Runs a viewer command.",
                "input_schema": {"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]},
                "actions": actions,
            },
        },
        "keys": bound,
    })
}

fn title(name: &str) -> String {
    let words: Vec<&str> = name.split('_').map(|w| if w == "toc" { "table of contents" } else { w }).collect();
    let mut title = words.join(" ");
    if let Some(first) = title.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    title
}

fn scrolls(cmd: Cmd) -> bool {
    use Cmd::{Bottom, HalfDown, HalfUp, LineDown, LineUp, ScreenDown, ScreenUp, ScrollLeft, ScrollRight, TocDown, TocUp, Top};
    matches!(cmd, LineDown | LineUp | HalfDown | HalfUp | ScreenDown | ScreenUp | Top | Bottom | ScrollLeft | ScrollRight | TocDown | TocUp)
}

fn rex_key(key: Key) -> Option<String> {
    let name = match key {
        Key::Char(' ') => "space",
        Key::Char(c) => return Some(c.to_string()),
        Key::Ctrl('i') => "tab",
        Key::Ctrl(c) => return Some(format!("ctrl+{c}")),
        Key::Up => "up",
        Key::Down => "down",
        Key::Left => "left",
        Key::Right => "right",
        Key::PageUp => "pgup",
        Key::PageDown => "pgdown",
        Key::Home => "home",
        Key::End => "end",
        Key::Backspace => "backspace",
        _ => return None,
    };
    Some(name.into())
}

/// The bytes a terminal sends for a key that can be bound.
fn key_bytes(key: Key) -> Vec<u8> {
    let bytes: &[u8] = match key {
        Key::Char(c) => return c.to_string().into_bytes(),
        Key::Ctrl(c @ 'a'..='z') => return vec![c as u8 - b'a' + 1],
        Key::Backspace => b"\x7f",
        Key::Up => b"\x1b[A",
        Key::Down => b"\x1b[B",
        Key::Right => b"\x1b[C",
        Key::Left => b"\x1b[D",
        Key::Home => b"\x1b[H",
        Key::End => b"\x1b[F",
        Key::PageUp => b"\x1b[5~",
        Key::PageDown => b"\x1b[6~",
        _ => b"",
    };
    bytes.to_vec()
}

/// Runs a command by typing its own key into the viewer, so it acts as that key would.
pub(super) fn type_command(block: &Block, map: &Keymap, command: &str) -> Result<(), (&'static str, String)> {
    let shown = term::printable(command);
    let cmd = keys::commands().find(|&(c, n)| n == command && !c.preview()).ok_or_else(|| ("invalid_input", format!("unknown command {shown}")))?.0;
    let bind = map.hint(cmd).ok_or_else(|| ("invalid_input", format!("{shown} has no key in config.toml")))?;
    let pty = lock(block).pty.clone().ok_or(("conflict", "the block has no running viewer".to_string()))?;
    let bytes: Vec<u8> = bind.keys().into_iter().flat_map(key_bytes).collect();
    // This thread serves every block, so a viewer that stopped reading must not hold it.
    if !ready(&pty, libc::POLLOUT, 0) || (&mut &*pty).write_all(&bytes).is_err() {
        return Err(("conflict", "the viewer isn't taking input".to_string()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rex_names_each_kind_of_key() {
        for (bind, name) in [
            ("Space", "space"),
            ("b", "b"),
            ("G", "G"),
            ("Tab", "tab"),
            ("Ctrl-E", "ctrl+e"),
            ("Up", "up"),
            ("Down", "down"),
            ("Left", "left"),
            ("Right", "right"),
            ("PgUp", "pgup"),
            ("PgDn", "pgdown"),
            ("Home", "home"),
            ("End", "end"),
            ("Backspace", "backspace"),
        ] {
            let Some(Bind::One(key)) = keys::parse(bind) else { panic!("{bind}") };
            assert_eq!(rex_key(key).as_deref(), Some(name), "{bind}");
        }
    }

    #[test]
    fn the_viewer_reads_each_default_key_back() {
        let map = Keymap::default();
        for (cmd, name) in keys::commands() {
            for bind in map.binds(cmd) {
                let mut bytes: Vec<u8> = bind.keys().into_iter().flat_map(key_bytes).collect();
                assert_eq!(term::parse_keys(&mut bytes, false), bind.keys(), "{name}");
            }
        }
    }

    #[test]
    fn the_default_keys_are_advertised_with_their_actions() {
        let api = api(&Keymap::default());
        let actions = api["methods"]["run"]["actions"].as_array().cloned().unwrap_or_default();
        let action = |name: &str| actions.iter().find(|a| a["name"] == name).cloned().unwrap_or_default();
        assert_eq!(action("line_down"), json!({"name": "line_down", "title": "Line down", "description": "Down a line", "args": {"command": "line_down"}, "no_palette": true, "repeats": true}));
        assert_eq!(action("toggle_toc"), json!({"name": "toggle_toc", "title": "Toggle table of contents", "description": "Show or hide the table of contents", "args": {"command": "toggle_toc"}}));
        // `toc_down` has no key, and the preview commands work only in the file list.
        assert!(action("toc_down").is_null() && action("preview_line_down").is_null());
        assert!(actions.iter().all(|a| a["description"] != ""));
        let bound = api["keys"].as_array().cloned().unwrap_or_default();
        let of = |name: &str| bound.iter().filter(|k| k["action"] == name).filter_map(|k| k["key"].as_str()).collect::<Vec<_>>();
        assert_eq!(of("line_down"), ["down", "j", "ctrl+e"]);
        assert_eq!(of("top"), ["home"]);
    }
}
