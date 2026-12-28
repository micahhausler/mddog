//! `mdd --rex-plugin`, a Rex block plugin. Rex starts one, and it runs `mdd -- FILE` on a pty for each block and copies
//! bytes between the pty and the block's terminal stream.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::FromRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::viewer::keys::Keymap;
use crate::{config, resume, term};

mod creator;
mod terminal;

use creator::{creators, type_command};
use terminal::Terminal;

const REVISION: u64 = 75;
const PIPES: &str = "REX_PLUGIN_PIPES";

/// The longest `data.closed` message, in bytes.
const MAX_MESSAGE: usize = 1024;

/// How long a viewer gets after `SIGTERM` before `SIGKILL`.
const KILL_AFTER: Duration = Duration::from_secs(2);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct Size {
    cols: u32,
    rows: u32,
    cell_w: u32,
    cell_h: u32,
}

impl Size {
    fn winsize(self) -> libc::winsize {
        let fit = |n: u32| u16::try_from(n).unwrap_or(u16::MAX);
        libc::winsize { ws_col: fit(self.cols), ws_row: fit(self.rows), ws_xpixel: fit(self.cols.saturating_mul(self.cell_w)), ws_ypixel: fit(self.rows.saturating_mul(self.cell_h)) }
    }
}

#[derive(Default)]
struct State {
    path: Option<PathBuf>,
    size: Size,
    /// Counts terminal streams, so the threads of a replaced one leave the block alone.
    stream: u64,
    /// The stream or the block is gone, so no viewer starts.
    closed: bool,
    pid: Option<i32>,
    pty: Option<Arc<File>>,
    /// The plugin asked the running viewer to stop.
    stopped: bool,
    /// Start the viewer again on the same stream, after `open` on a block that already shows a file.
    again: bool,
}

type Block = Arc<Mutex<State>>;

/// Viewers not yet waited for. A pid is signaled only while it is listed, so it can't name another process.
static LIVE: Mutex<Vec<i32>> = Mutex::new(Vec::new());

fn signal(pid: i32, sig: i32) {
    let live = lock(&LIVE);
    if live.contains(&pid) {
        // SAFETY: kill takes plain integers, and the pid is a child that hasn't been waited for.
        unsafe { libc::kill(pid, sig) };
    }
}

fn signal_all(sig: i32) {
    for &pid in lock(&LIVE).iter() {
        // SAFETY: as in `signal`, with the list locked.
        unsafe { libc::kill(pid, sig) };
    }
}

fn reap(child: &mut Child) -> Option<ExitStatus> {
    let mut live = lock(&LIVE);
    let status = child.try_wait().unwrap_or_else(|_| Some(ExitStatus::from_raw(0)))?;
    live.retain(|&p| p.cast_unsigned() != child.id());
    Some(status)
}

fn stop(s: &mut State) {
    s.stopped = true;
    if let Some(pid) = s.pid {
        signal(pid, libc::SIGTERM);
    }
}

fn close(block: &Block) {
    let mut s = lock(block);
    (s.closed, s.again) = (true, false);
    stop(&mut s);
}

#[derive(Clone)]
struct Out(Arc<Mutex<File>>);

impl Out {
    fn send(&self, m: &Value) {
        let mut line = m.to_string().into_bytes();
        line.push(b'\n');
        let _ = lock(&self.0).write_all(&line);
    }

    fn ok(&self, id: &Value) {
        self.send(&json!({"type": "reply", "id": id}));
    }

    fn result(&self, id: &Value, result: &Value) {
        self.send(&json!({"type": "reply", "id": id, "result": result}));
    }

    fn error(&self, id: &Value, code: &str, message: &str) {
        self.send(&json!({"type": "reply", "id": id, "error": {"code": code, "message": message}}));
    }

    fn checkpoint(&self, block_id: &str) {
        self.send(&json!({"type": "block.action", "block_id": block_id, "action": {"type": "checkpoint"}}));
    }
}

pub fn run() -> i32 {
    let Some((input, out)) = pipes() else {
        eprintln!("mdd: --rex-plugin is for Rex to start, from a rex.plugin line in its init.lua");
        return 2;
    };
    // A viewer shows the error itself, so the plugin goes on with the default keys.
    if let Err(e) = config::load() {
        eprintln!("mdd: config: {e}");
    }
    let mut plugin = Plugin { out, endpoint: PathBuf::new(), keys: &config::get().keys, blocks: HashMap::new() };
    let mut grace = Duration::from_secs(1);
    let mut code = 0;
    for line in BufReader::new(input).split(b'\n') {
        let Ok(line) = line else { break };
        let Ok(m) = serde_json::from_slice::<Value>(&line) else { continue };
        match m["type"].as_str().unwrap_or_default() {
            "hello" => {
                if let Err(why) = plugin.hello(&m) {
                    eprintln!("mdd: {why}");
                    plugin.out.send(&json!({"type": "bye", "reason": why}));
                    code = 1;
                    break;
                }
            }
            "shutdown" => {
                grace = m["grace_ms"].as_u64().map_or(grace, Duration::from_millis);
                plugin.stop_viewers(grace);
                plugin.out.send(&json!({"type": "bye", "reason": "shutdown"}));
                return 0;
            }
            kind => plugin.message(kind, &m),
        }
    }
    plugin.stop_viewers(grace);
    code
}

/// The control pipes Rex names in `REX_PLUGIN_PIPES`, kept from the viewers.
fn pipes() -> Option<(File, Out)> {
    let var = std::env::var(PIPES).ok()?;
    let (r, w) = var.split_once(',')?;
    let take = |fd: &str| {
        let fd: i32 = fd.parse().ok().filter(|&fd| fd > 2)?;
        // SAFETY: F_SETFD takes plain integers, and fails on a descriptor that isn't open.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return None;
        }
        // SAFETY: Rex opened the descriptor for this process, and nothing else owns it.
        Some(unsafe { File::from_raw_fd(fd) })
    };
    if r == w {
        return None;
    }
    Some((take(r)?, Out(Arc::new(Mutex::new(take(w)?)))))
}

struct Plugin {
    out: Out,
    endpoint: PathBuf,
    keys: &'static Keymap,
    blocks: HashMap<String, Block>,
}

impl Plugin {
    fn hello(&mut self, m: &Value) -> Result<(), String> {
        let (new, old) = (m["api_revision"].as_u64().unwrap_or(0), m["api_min_revision"].as_u64().unwrap_or(0));
        if !(old..=new).contains(&REVISION) {
            return Err(format!("mdd speaks Rex API revision {REVISION}, and this Rex speaks {old} to {new}"));
        }
        self.endpoint = m["data_endpoint"].as_str().unwrap_or_default().into();
        self.out.send(&json!({"type": "welcome", "api_revision": REVISION, "version": env!("CARGO_PKG_VERSION"), "creators": creators(self.keys)}));
        Ok(())
    }

    fn message(&mut self, kind: &str, m: &Value) {
        let id = &m["id"];
        let block_id = m["block_id"].as_str().unwrap_or_default();
        match kind {
            "ping" => self.out.ok(id),
            "block.create" => match new_path(&m["options"]["path"]) {
                Ok(path) => {
                    self.add(block_id, path);
                    self.out.ok(id);
                }
                Err((code, why)) => self.out.error(id, code, &why),
            },
            "block.restore" => {
                let saved = m["dir"].as_str().and_then(|d| load(Path::new(d)));
                let path = saved.filter(|p| p.is_absolute()).or_else(|| m["options"]["path"].as_str().map(PathBuf::from).filter(|p| p.is_absolute()));
                self.add(block_id, path);
                self.out.ok(id);
            }
            "block.call" => self.call(block_id, m),
            "block.event" => self.out.send(&json!({"type": "ack", "block_id": block_id, "seq": m["seq"]})),
            "block.snapshot" => {
                let path = self.blocks.get(block_id).and_then(|b| lock(b).path.clone());
                match (path, m["dir"].as_str()) {
                    (Some(p), Some(dir)) => match std::fs::write(Path::new(dir).join("path"), p.as_os_str().as_bytes()) {
                        Ok(()) => self.out.ok(id),
                        Err(e) => self.out.error(id, "internal", &format!("can't save the path: {}", crate::error::io(&e))),
                    },
                    _ => self.out.ok(id),
                }
            }
            "terminal.open" => self.terminal(block_id, m),
            "block.close" => {
                if let Some(b) = self.blocks.remove(block_id) {
                    close(&b);
                }
                self.out.ok(id);
            }
            // A newer server can add messages.
            _ => {}
        }
    }

    fn add(&mut self, block_id: &str, path: Option<PathBuf>) {
        let block = Arc::new(Mutex::new(State { path, ..State::default() }));
        if let Some(old) = self.blocks.insert(block_id.into(), block) {
            close(&old);
        }
    }

    fn call(&self, block_id: &str, m: &Value) {
        let id = &m["id"];
        let Some(block) = self.blocks.get(block_id) else {
            return self.out.error(id, "not_found", "no such block");
        };
        match m["method"].as_str() {
            Some("open") => {
                let at = m["args"]["index"].as_u64().and_then(|i| usize::try_from(i).ok()).unwrap_or(0);
                let item = &m["args"]["items"][at];
                let file = item["path"].as_str().filter(|_| item["kind"] == "file").map(PathBuf::from);
                match file.filter(|p| p.is_absolute()) {
                    Some(path) => {
                        let mut s = lock(block);
                        s.path = Some(path);
                        if s.pid.is_some() && !s.closed {
                            s.again = true;
                            stop(&mut s);
                        }
                        drop(s);
                        self.out.result(id, &json!({}));
                        self.out.checkpoint(block_id);
                    }
                    None => self.out.result(id, &json!({"declined": true})),
                }
            }
            Some("run") => match type_command(block, self.keys, m["args"]["command"].as_str().unwrap_or_default()) {
                Ok(()) => self.out.result(id, &json!({})),
                Err((code, why)) => self.out.error(id, code, &why),
            },
            _ => self.out.error(id, "not_found", "no such method"),
        }
    }

    fn terminal(&self, block_id: &str, m: &Value) {
        let id = &m["id"];
        let Some(block) = self.blocks.get(block_id).cloned() else {
            return self.out.error(id, "not_found", "no such block");
        };
        let n = |k: &str| m["size"][k].as_u64().map_or(0, |v| u32::try_from(v).unwrap_or(u32::MAX));
        let stream = {
            let mut s = lock(&block);
            stop(&mut s);
            s.stream += 1;
            s.size = Size { cols: n("columns"), rows: n("rows"), cell_w: n("cell_width"), cell_h: n("cell_height") };
            (s.closed, s.again, s.pid, s.pty) = (false, false, None, None);
            s.stream
        };
        self.out.ok(id);
        let terminal =
            Terminal { block, block_id: block_id.into(), stream, env: m["env"].as_array().into_iter().flatten().filter_map(|v| v.as_str()).map(str::to_string).collect(), out: self.out.clone() };
        let token = m["token"].as_str().and_then(resume::decode).unwrap_or_default();
        let (endpoint, stream_id) = (self.endpoint.clone(), m["stream_id"].clone());
        std::thread::spawn(move || {
            let (count, failed) = terminal.serve(&endpoint, &token);
            let mut closed = json!({"type": "data.closed", "block_id": terminal.block_id, "stream_id": stream_id, "count": count, "terminal_result": "done"});
            if let Some(why) = failed {
                eprintln!("mdd: {why}");
                closed["terminal_result"] = json!("failed");
                closed["message"] = json!(why[..why.floor_char_boundary(MAX_MESSAGE)]);
            }
            terminal.out.send(&closed);
        });
    }

    fn stop_viewers(&self, grace: Duration) {
        for b in self.blocks.values() {
            close(b);
        }
        signal_all(libc::SIGTERM);
        let gone = |limit: Duration| {
            let end = Instant::now() + limit;
            while !lock(&LIVE).is_empty() {
                if Instant::now() >= end {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            true
        };
        // Within Rex's grace period, so the viewers never outlive the plugin.
        if !gone(grace.mul_f32(0.7).min(KILL_AFTER)) {
            signal_all(libc::SIGKILL);
            gone(grace.mul_f32(0.1));
        }
    }
}

/// The `path` option of a new block.
fn new_path(option: &Value) -> Result<Option<PathBuf>, (&'static str, String)> {
    if option.is_null() {
        return Ok(None);
    }
    let Some(path) = option.as_str() else {
        return Err(("invalid_input", "path must be a string".into()));
    };
    let shown = term::printable(path);
    if !Path::new(path).is_absolute() {
        return Err(("invalid_input", format!("path must be absolute, not {shown}")));
    }
    match std::fs::metadata(path) {
        Ok(_) => Ok(Some(path.into())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(("not_found", format!("{shown}: no such file"))),
        Err(e) => Err(("invalid_input", format!("{shown}: {}", crate::error::io(&e)))),
    }
}

/// The path `block.snapshot` saved.
fn load(dir: &Path) -> Option<PathBuf> {
    let bytes = std::fs::read(dir.join("path")).ok().filter(|b| !b.is_empty())?;
    Some(OsString::from_vec(bytes).into())
}
