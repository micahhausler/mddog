//! Plays the Rex server to a real `mdd --rex-plugin`: two pipes for the control messages and a socket for the terminal
//! streams.

#![allow(clippy::unwrap_used, reason = "a failed step should fail the test")]

use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

mod pty;
use pty::until_some as until;

const LIMIT: Duration = Duration::from_secs(30);
const EXE: &str = env!("CARGO_BIN_EXE_mdd");
const PLACED: &[u8] = b"a=p,";

/// A new Rex pane's answer to the viewer's probe: a dark scheme report, a 10 by 20 cell, and Kitty graphics.
const PROBE: &[u8] = b"\x1b[?997;1n\x1b[6;20;10t\x1bP>|rex\x1b\\\x1b[?2026;2$y\x1b_Gi=4001;OK\x1b\\\x1b_Gi=4002;EINVAL\x1b\\\x1b_Gi=4003;EINVAL\x1b\\\x1b[?62;22c";

/// A folder for one test, short enough for a socket path.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("mddog-rex-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("mddog")).unwrap();
        Dir(std::fs::canonicalize(dir).unwrap())
    }

    fn file(&self, name: &str, text: &str) -> PathBuf {
        let path = self.0.join(name);
        std::fs::write(&path, text).unwrap();
        path
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Whether some process has `needle` in its command line.
fn running(needle: &Path) -> bool {
    let ps = Command::new("ps").args(["-A", "-ww", "-o", "args="]).output().unwrap();
    String::from_utf8_lossy(&ps.stdout).contains(needle.to_str().unwrap())
}

/// The plugin, with the test as its server.
struct Rex {
    child: Child,
    control: Option<std::io::PipeWriter>,
    messages: Receiver<Value>,
    /// Messages read while waiting for another.
    unread: Vec<Value>,
    listener: UnixListener,
    socket: PathBuf,
    ids: u64,
    streams: u64,
}

impl Drop for Rex {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.socket);
    }
}

static SOCKETS: AtomicUsize = AtomicUsize::new(0);

fn dup_above_stderr(fd: &impl AsRawFd) -> OwnedFd {
    // SAFETY: F_DUPFD_CLOEXEC takes plain integers, and returns a new descriptor that nothing else owns.
    let new = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10) };
    assert!(new >= 0, "{}", std::io::Error::last_os_error());
    // SAFETY: as above.
    unsafe { OwnedFd::from_raw_fd(new) }
}

fn plugin_command(exe: &Path, dir: &Dir) -> Command {
    let mut cmd = Command::new(exe);
    cmd.arg("--rex-plugin")
        .env("HOME", &dir.0)
        .env("XDG_CONFIG_HOME", &dir.0)
        .env("MDDOG_CACHE_DIR", std::env::temp_dir().join("mddog-test-cache"))
        // Viewers must not see these, or they refuse to start.
        .env("TMUX", "/nonexistent,1,0")
        .env("ZELLIJ", "0")
        .env_remove("MDDOG_SCALE")
        .env_remove("MDDOG_DISPLAY_SCALE")
        .env_remove("MDDOG_TRACE")
        .env_remove("OSC7577_TOKEN")
        .env_remove("SSH_CONNECTION")
        .env_remove("SSH_CLIENT")
        .env_remove("SSH_TTY")
        .env_remove("VISUAL")
        .env_remove("LC_TERMINAL");
    cmd
}

impl Rex {
    fn spawn(exe: &Path, dir: &Dir, env: &[(&str, &OsStr)]) -> Rex {
        let socket = dir.0.join(format!("s{}", SOCKETS.fetch_add(1, Ordering::Relaxed)));
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (to_plugin, control) = std::io::pipe().unwrap();
        let (replies, from_plugin) = std::io::pipe().unwrap();
        let (read, write) = (dup_above_stderr(&to_plugin), dup_above_stderr(&from_plugin));
        let mut cmd = plugin_command(exe, dir);
        cmd.env("REX_PLUGIN_PIPES", "3,4").envs(env.iter().copied()).stdin(Stdio::null());
        let (r, w) = (read.as_raw_fd(), write.as_raw_fd());
        // SAFETY: dup2 is async-signal-safe, and both sources are above 4.
        unsafe {
            cmd.pre_exec(move || {
                if libc::dup2(r, 3) < 0 || libc::dup2(w, 4) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = cmd.spawn().unwrap();
        drop((to_plugin, from_plugin, read, write));
        let (send, messages) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(replies).lines().map_while(Result::ok) {
                let _ = send.send(serde_json::from_str(&line).unwrap());
            }
        });
        Rex { child, control: Some(control), messages, unread: Vec::new(), listener, socket, ids: 0, streams: 1 }
    }

    fn hello(&mut self, min: u64, max: u64) {
        self.send(&json!({"type": "hello", "api_revision": max, "api_min_revision": min, "data_endpoint": self.socket}));
    }

    /// A plugin that has said welcome.
    fn start(dir: &Dir, env: &[(&str, &OsStr)]) -> Rex {
        Rex::start_exe(EXE.as_ref(), dir, env)
    }

    fn start_exe(exe: &Path, dir: &Dir, env: &[(&str, &OsStr)]) -> Rex {
        let mut rex = Rex::spawn(exe, dir, env);
        rex.hello(72, 75);
        rex.message("welcome", |m| m["type"] == "welcome");
        rex
    }

    fn send(&mut self, message: &Value) {
        writeln!(self.control.as_mut().unwrap(), "{message}").unwrap();
    }

    fn message(&mut self, what: &str, wanted: impl Fn(&Value) -> bool) -> Value {
        if let Some(i) = self.unread.iter().position(&wanted) {
            return self.unread.remove(i);
        }
        let end = Instant::now() + LIMIT;
        loop {
            let m = self.messages.recv_timeout(end.saturating_duration_since(Instant::now())).unwrap_or_else(|e| panic!("no {what}: {e}. Got {:?}", self.unread));
            if wanted(&m) {
                return m;
            }
            self.unread.push(m);
        }
    }

    fn request(&mut self, mut message: Value) -> Value {
        self.ids += 1;
        let id = self.ids;
        message["id"] = json!(id);
        self.send(&message);
        self.message("a reply", |m| m["type"] == "reply" && m["id"] == id)
    }

    fn create(&mut self, block: &str, options: Value) -> Value {
        self.request(json!({"type": "block.create", "block_id": block, "creator": "dev.mddog", "flavor": "markdown", "options": options}))
    }

    fn restore(&mut self, block: &str, dir: &Path) -> Value {
        self.request(json!({"type": "block.restore", "block_id": block, "creator": "dev.mddog", "flavor": "markdown", "dir": dir, "options": {}}))
    }

    fn open(&mut self, block: &str, file: &Path) -> Value {
        let args = json!({"items": [{"kind": "file", "path": file}], "index": 0});
        self.request(json!({"type": "block.call", "block_id": block, "method": "open", "args": args}))
    }

    fn checkpoint(&mut self, block: &str) {
        self.message("a checkpoint", |m| m["type"] == "block.action" && m["block_id"] == block && m["action"]["type"] == "checkpoint");
    }

    /// The path `block.snapshot` saves.
    fn snapshot(&mut self, block: &str, dir: &Path) -> Vec<u8> {
        std::fs::create_dir_all(dir).unwrap();
        let reply = self.request(json!({"type": "block.snapshot", "block_id": block, "dir": dir}));
        assert!(reply["error"].is_null(), "{reply}");
        std::fs::read(dir.join("path")).unwrap()
    }

    /// `terminal.open`, and the stream the plugin connects for it.
    fn terminal(&mut self, block: &str) -> Stream {
        self.streams += 1;
        let stream = self.streams;
        // 16 bytes in unpadded base64url.
        let token = format!("{stream:0>21}A");
        let size = json!({"columns": 100, "rows": 40, "cell_width": 10, "cell_height": 20});
        let reply = self.request(json!({"type": "terminal.open", "block_id": block, "stream_id": stream, "token": token, "size": size, "env": ["TERM=xterm-256color", "COLORTERM=truecolor"]}));
        assert!(reply["error"].is_null(), "{reply}");
        let sock = until("the data connection", || self.listener.accept().ok()).0;
        sock.set_nonblocking(false).unwrap();
        Stream::new(sock, stream)
    }

    /// Waits for `data.closed`, and checks its count against what arrived.
    fn closed(&mut self, stream: &Stream) -> Value {
        let m = self.message("data.closed", |m| m["type"] == "data.closed" && m["stream_id"] == stream.id);
        until("the end of the stream", || stream.ended().then_some(()));
        assert_eq!(m["count"].as_u64().unwrap(), stream.out.lock().unwrap().len() as u64, "{m}");
        m
    }

    fn exit(&mut self) -> Option<i32> {
        until("the plugin to exit", || self.child.try_wait().unwrap()).code()
    }
}

struct Stream {
    id: u64,
    sock: Arc<Mutex<UnixStream>>,
    out: Arc<Mutex<Vec<u8>>>,
    header: Arc<Mutex<Vec<u8>>>,
    reader: std::thread::JoinHandle<()>,
}

fn write_frame(sock: &Mutex<UnixStream>, kind: u8, body: &[u8]) {
    let len = u32::try_from(body.len()).unwrap().to_be_bytes();
    let _ = sock.lock().unwrap().write_all(&[&[kind], len.as_slice(), body].concat());
}

impl Stream {
    fn new(sock: UnixStream, id: u64) -> Stream {
        let mut reader = sock.try_clone().unwrap();
        let (sock, out, header) = (Arc::new(Mutex::new(sock)), Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(Vec::new())));
        let (writer, seen, head) = (sock.clone(), out.clone(), header.clone());
        let reader = std::thread::spawn(move || {
            let mut first = [0; 17];
            if reader.read_exact(&mut first).is_err() {
                return;
            }
            *head.lock().unwrap() = first.to_vec();
            let mut buf = vec![0; 1 << 16];
            // Each viewer on the stream probes the terminal once.
            let mut checked = 0;
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                let mut all = seen.lock().unwrap();
                all.extend_from_slice(&buf[..n]);
                let mut probes = 0;
                while let Some(i) = find(&all[checked..], b"\x1b[c") {
                    checked += i + 3;
                    probes += 1;
                }
                drop(all);
                for _ in 0..probes {
                    write_frame(&writer, 1, PROBE);
                }
            }
        });
        Stream { id, sock, out, header, reader }
    }

    fn len(&self) -> usize {
        self.out.lock().unwrap().len()
    }

    fn wait(&self, from: usize, needle: &[u8]) -> usize {
        until(&format!("{:?} in the stream", String::from_utf8_lossy(needle)), || find(&self.out.lock().unwrap()[from..], needle).map(|i| from + i))
    }

    /// Waits for the viewer to show a page named `title`.
    fn shows(&self, from: usize, title: &str) {
        let at = self.wait(from, title.as_bytes());
        self.wait(from.max(at.saturating_sub(1)), PLACED);
    }

    fn keys(&self, keys: &[u8]) {
        write_frame(&self.sock, 1, keys);
    }

    fn ended(&self) -> bool {
        self.reader.is_finished()
    }
}

#[test]
fn the_handshake_takes_only_a_range_with_revision_75() {
    let dir = Dir::new("hello");
    for (min, max) in [(72, 75), (75, 75), (75, 80)] {
        let mut rex = Rex::spawn(EXE.as_ref(), &dir, &[]);
        rex.hello(min, max);
        let welcome = rex.message("welcome", |m| m["type"] == "welcome");
        assert_eq!(welcome["api_revision"], 75);
        let creator = &welcome["creators"][0];
        assert_eq!(creator["name"], "dev.mddog");
        assert_eq!(creator["flavors"][0]["name"], "markdown");
        assert_eq!(creator["flavors"][0]["ui"], json!(["terminal"]));
        assert_eq!(creator["flavors"][0]["open"][0]["types"], json!(["text/markdown", "text/x-markdown"]));
        assert_eq!(rex.request(json!({"type": "ping"}))["type"], "reply");
        rex.send(&json!({"type": "something.new", "id": 99}));
        rex.send(&json!({"type": "block.event", "block_id": "block:1", "seq": 7, "event": {}}));
        rex.message("an ack", |m| m["type"] == "ack" && m["seq"] == 7);
    }
    for (min, max) in [(76, 80), (60, 74)] {
        let mut rex = Rex::spawn(EXE.as_ref(), &dir, &[]);
        rex.hello(min, max);
        let bye = rex.message("bye", |m| m["type"] == "bye");
        let reason = bye["reason"].as_str().unwrap();
        assert!(reason.contains("75") && reason.contains(&format!("{min} to {max}")), "{reason}");
        assert_eq!(rex.exit(), Some(1));
    }
}

#[test]
fn without_rex_the_flag_says_who_starts_it() {
    let out = Command::new(EXE).arg("--rex-plugin").env_remove("REX_PLUGIN_PIPES").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.lines().count() == 1 && err.contains("Rex"), "{err}");
    assert!(out.stdout.is_empty());
}

#[test]
fn a_new_block_needs_an_absolute_path_that_exists() {
    let dir = Dir::new("create");
    let mut rex = Rex::start(&dir, &[]);
    let missing = dir.0.join("gone.md");
    for (path, why) in [(json!("a.md"), "absolute"), (json!(3), "string"), (json!(missing), "no such file")] {
        let reply = rex.create("block:1", json!({"path": path}));
        let message = reply["error"]["message"].as_str().unwrap_or_default();
        assert!(message.contains(why), "{reply}");
    }
    assert!(rex.create("block:1", json!({}))["error"].is_null());
    assert!(rex.create("block:2", json!({"path": dir.0}))["error"].is_null());
    let declined = rex.request(json!({"type": "block.call", "block_id": "block:1", "method": "open", "args": {"items": [{"kind": "directory", "path": dir.0}], "index": 0}}));
    assert_eq!(declined["result"], json!({"declined": true}));
    let unknown = rex.request(json!({"type": "block.call", "block_id": "block:1", "method": "nope", "args": {}}));
    assert_eq!(unknown["error"]["code"], "not_found");
}

#[test]
fn a_file_opens_resizes_and_quits() {
    let dir = Dir::new("open");
    let file = dir.file("alpha.md", &"# Alpha\n\ntext\n\n".repeat(40));
    let trace = dir.0.join("trace.log");
    let mut rex = Rex::start(&dir, &[("MDDOG_TRACE", trace.as_os_str())]);
    assert!(rex.create("block:1", json!({}))["error"].is_null());
    assert_eq!(rex.open("block:1", &file)["result"], json!({}));
    let stream = rex.terminal("block:1");
    stream.shows(0, "alpha.md");
    assert_eq!(stream.header.lock().unwrap().first(), Some(&1));

    let seen = || std::fs::read_to_string(&trace).unwrap_or_default();
    assert!(seen().contains("cell=10x20"), "{}", seen());
    let size: Vec<u8> = [60u32, 20, 9, 18].iter().flat_map(|n| n.to_be_bytes()).collect();
    let before = stream.len();
    // Types the plugin doesn't know are skipped.
    write_frame(&stream.sock, 3, &[0]);
    write_frame(&stream.sock, 2, &size);
    until("a redraw at the new size", || seen().contains("cell=9x18").then_some(()));
    stream.wait(before, PLACED);

    stream.keys(b"q");
    let closed = rex.closed(&stream);
    assert_eq!(closed["terminal_result"], "done", "{closed}");
    assert!(rex.request(json!({"type": "block.close", "block_id": "block:1"}))["error"].is_null());
}

#[test]
fn open_on_a_running_block_replaces_the_viewer_on_the_same_stream() {
    let dir = Dir::new("replace");
    let (one, two) = (dir.file("one.md", "# One\n"), dir.file("two.md", "# Two\n"));
    let mut rex = Rex::start(&dir, &[]);
    rex.create("block:1", json!({"path": one}));
    let stream = rex.terminal("block:1");
    stream.shows(0, "one.md");
    let before = stream.len();
    assert_eq!(rex.open("block:1", &two)["result"], json!({}));
    stream.shows(before, "two.md");
    rex.checkpoint("block:1");
    assert_eq!(rex.snapshot("block:1", &dir.0.join("saved")), two.as_os_str().as_bytes());
    assert!(!running(&one));
    stream.keys(b"q");
    assert_eq!(rex.closed(&stream)["terminal_result"], "done");
}

#[test]
fn a_followed_link_is_where_the_block_comes_back() {
    let dir = Dir::new("link");
    let first = dir.file("first.md", "[next](second.md)\n");
    let second = dir.file("second.md", "# Second\n");
    let saved = dir.0.join("saved");
    let mut rex = Rex::start(&dir, &[]);
    rex.create("block:1", json!({"path": first}));
    let stream = rex.terminal("block:1");
    stream.shows(0, "first.md");
    let before = stream.len();
    // `f` labels the links, and the first label is `s`.
    stream.keys(b"fs");
    stream.shows(before, "second.md");
    rex.checkpoint("block:1");
    until("the second file in the snapshot", || (rex.snapshot("block:1", &saved) == second.as_os_str().as_bytes()).then_some(()));
    // The report passes through to Rex.
    stream.wait(before, b"\x1b]7577;");
    rex.send(&json!({"type": "shutdown", "grace_ms": 5000}));
    rex.message("bye", |m| m["type"] == "bye");
    assert_eq!(rex.exit(), Some(0));

    let mut rex = Rex::start(&dir, &[]);
    assert!(rex.restore("block:1", &saved)["error"].is_null());
    let stream = rex.terminal("block:1");
    stream.shows(0, "second.md");
}

#[test]
fn a_saved_path_that_is_not_utf8_is_kept() {
    let dir = Dir::new("bytes");
    let saved = dir.0.join("saved");
    std::fs::create_dir_all(&saved).unwrap();
    let name = [dir.0.as_os_str().as_bytes(), b"/n\xffme.md"].concat();
    std::fs::write(saved.join("path"), &name).unwrap();
    let mut rex = Rex::start(&dir, &[]);
    assert!(rex.restore("block:1", &saved)["error"].is_null());
    assert_eq!(rex.snapshot("block:1", &dir.0.join("again")), name);
}

#[test]
fn a_viewer_that_fails_leaves_its_error_on_the_stream() {
    let dir = Dir::new("fail");
    let file = dir.file("gone.md", "# Gone\n");
    let saved = dir.0.join("saved");
    let mut rex = Rex::start(&dir, &[]);
    rex.create("block:1", json!({"path": file}));
    rex.snapshot("block:1", &saved);
    std::fs::remove_file(&file).unwrap();
    assert!(rex.restore("block:2", &saved)["error"].is_null());
    let stream = rex.terminal("block:2");
    let closed = rex.closed(&stream);
    assert_eq!(closed["terminal_result"], "failed", "{closed}");
    assert!(closed["message"].as_str().unwrap().contains("status 2"), "{closed}");
    stream.wait(0, b"no such file");
}

#[test]
fn four_blocks_at_once_each_end_with_q() {
    let dir = Dir::new("four");
    let mut rex = Rex::start(&dir, &[]);
    let names = ["b1.md", "b2.md", "b3.md", "b4.md"];
    for name in names {
        let file = dir.file(name, "# Page\n");
        rex.create(name, json!({"path": file}));
    }
    let streams: Vec<Stream> = names.iter().map(|n| rex.terminal(n)).collect();
    for (stream, name) in streams.iter().zip(names) {
        stream.shows(0, name);
    }
    for stream in &streams {
        stream.keys(b"q");
        assert_eq!(rex.closed(stream)["terminal_result"], "done");
    }
}

#[test]
fn a_closed_block_or_stream_stops_its_viewer() {
    let dir = Dir::new("close");
    let (one, two) = (dir.file("closed.md", "# One\n"), dir.file("canceled.md", "# Two\n"));
    let mut rex = Rex::start(&dir, &[]);
    rex.create("block:1", json!({"path": one}));
    rex.create("block:2", json!({"path": two}));
    let first = rex.terminal("block:1");
    let second = rex.terminal("block:2");
    first.shows(0, "closed.md");
    second.shows(0, "canceled.md");
    assert!(running(&one) && running(&two));
    rex.request(json!({"type": "block.close", "block_id": "block:1"}));
    assert_eq!(rex.closed(&first)["terminal_result"], "done");
    second.sock.lock().unwrap().shutdown(std::net::Shutdown::Both).unwrap();
    rex.message("data.closed", |m| m["type"] == "data.closed" && m["stream_id"] == second.id);
    until("no viewer", || (!running(&one) && !running(&two)).then_some(()));
}

#[test]
fn a_replaced_binary_still_starts_viewers() {
    // Hard links, since a test that writes a program while others fork can find it busy.
    let bin = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("rex-replaced-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&bin);
    std::fs::create_dir_all(&bin).unwrap();
    let exe = bin.join("mdd");
    std::fs::hard_link(EXE, &exe).unwrap();
    let dir = Dir::new("upgrade");
    let file = dir.file("after.md", "# After\n");
    let mut rex = Rex::start_exe(&exe, &dir, &[]);
    std::fs::remove_file(&exe).unwrap();
    std::fs::hard_link(EXE, &exe).unwrap();
    rex.create("block:1", json!({"path": file}));
    let stream = rex.terminal("block:1");
    stream.shows(0, "after.md");
    let _ = std::fs::remove_dir_all(&bin);
}

#[test]
fn no_viewer_outlives_the_plugin() {
    let dir = Dir::new("shutdown");
    for end in ["shutdown", "eof"] {
        let file = dir.file(&format!("{end}.md"), "# Page\n");
        let mut rex = Rex::start(&dir, &[]);
        rex.create("block:1", json!({"path": file}));
        let stream = rex.terminal("block:1");
        stream.shows(0, &format!("{end}.md"));
        assert!(running(&file));
        if end == "shutdown" {
            rex.send(&json!({"type": "shutdown", "grace_ms": 5000}));
            rex.message("bye", |m| m["type"] == "bye");
        } else {
            rex.control = None;
        }
        assert_eq!(rex.exit(), Some(0), "{end}");
        until("no viewer", || (!running(&file)).then_some(()));
    }
}

/// The keys `welcome` advertises for a command.
fn keys_of<'a>(welcome: &'a Value, command: &str) -> Vec<&'a str> {
    let keys = welcome["creators"][0]["api"]["keys"].as_array().unwrap();
    keys.iter().filter(|k| k["action"] == command).map(|k| k["key"].as_str().unwrap()).collect()
}

fn welcome(rex: &mut Rex) -> Value {
    rex.hello(72, 75);
    rex.message("welcome", |m| m["type"] == "welcome")
}

#[test]
fn the_advertised_keys_follow_the_config() {
    let dir = Dir::new("keys");
    std::fs::write(dir.0.join("mddog/config.toml"), "[keys]\nscreen_up = [\"b\"]\nquit = []\nbottom = [\"zz\"]\n").unwrap();
    let welcome = welcome(&mut Rex::spawn(EXE.as_ref(), &dir, &[]));
    assert_eq!(keys_of(&welcome, "screen_up"), ["b"]);
    assert_eq!(keys_of(&welcome, "screen_down"), ["space", "pgdown", "ctrl+f"]);
    assert!(keys_of(&welcome, "quit").is_empty());
    assert!(keys_of(&welcome, "bottom").is_empty());
    let actions = welcome["creators"][0]["api"]["methods"]["run"]["actions"].as_array().unwrap();
    let has = |name: &str| actions.iter().any(|a| a["name"] == name);
    assert!(has("screen_up") && has("bottom") && !has("quit"));
}

#[test]
fn a_config_that_does_not_load_advertises_the_defaults() {
    let dir = Dir::new("badconfig");
    std::fs::write(dir.0.join("mddog/config.toml"), "[keys\n").unwrap();
    let welcome = welcome(&mut Rex::spawn(EXE.as_ref(), &dir, &[]));
    assert_eq!(keys_of(&welcome, "quit"), ["q"]);
}

#[test]
fn run_types_the_command_into_the_viewer() {
    let dir = Dir::new("run");
    std::fs::write(dir.0.join("mddog/config.toml"), "[keys]\nbottom = [\"zz\"]\ntoggle_wrap = []\n").unwrap();
    let file = dir.file("long.md", &"# Long\n\ntext\n\n".repeat(60));
    let trace = dir.0.join("trace.log");
    let mut rex = Rex::start(&dir, &[("MDDOG_TRACE", trace.as_os_str())]);
    rex.create("block:1", json!({"path": file}));
    let run = |rex: &mut Rex, command: &str| rex.request(json!({"type": "block.call", "block_id": "block:1", "method": "run", "args": {"command": command}}));
    assert_eq!(run(&mut rex, "line_down")["error"]["code"], "conflict");
    let stream = rex.terminal("block:1");
    stream.shows(0, "long.md");
    let seen = || std::fs::read_to_string(&trace).unwrap_or_default();
    let scrolled = |line: &str| line.contains(" view ") && line.split_once(" scroll=").is_some_and(|(_, s)| !s.starts_with("0 "));
    assert!(!seen().lines().any(scrolled), "{}", seen());
    assert_eq!(run(&mut rex, "line_down")["result"], json!({}));
    until("the page to move", || seen().lines().any(scrolled).then_some(()));
    // A sequence is typed whole.
    assert_eq!(run(&mut rex, "bottom")["result"], json!({}));
    until("both keys of the sequence", || (seen().matches("key Char('z')").count() == 2).then_some(()));
    for command in ["toggle_wrap", "preview_line_down", "nope"] {
        assert_eq!(run(&mut rex, command)["error"]["code"], "invalid_input", "{command}");
    }
    assert_eq!(run(&mut rex, "quit")["result"], json!({}));
    assert_eq!(rex.closed(&stream)["terminal_result"], "done");
}
