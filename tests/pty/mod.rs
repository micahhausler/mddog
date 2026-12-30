//! Runs `mdd` in a pseudo-terminal that answers as a terminal does.
#![allow(dead_code, reason = "each test binary uses a part of it")]

pub mod screen;
pub mod web;

use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The terminal's answer to the viewer's probe, for a cell `(width, height)` device pixels big. It answers all three
/// graphics queries: with one missing, the probe waits out its grace for it, and a resize sent in that wait comes
/// before the viewer reads its first size.
pub fn probe_reply(cell: (u16, u16)) -> Vec<u8> {
    [b"\x1b]11;rgb:0a0a/0a0a/0f0f\x1b\\".as_slice(), &silent_probe_reply(cell)].concat()
}

pub fn silent_probe_reply((w, h): (u16, u16)) -> Vec<u8> {
    format!("\x1b[6;{h};{w}t\x1bP>|libghostty\x1b\\\x1b[?2026;2$y\x1b_Gi=4001;OK\x1b\\\x1b_Gi=4002;EINVAL\x1b\\\x1b_Gi=4003;EINVAL\x1b\\\x1b[?62;22c").into_bytes()
}

/// A new Rex pane's answer: a dark scheme report and no background.
pub fn rex_probe_reply(cell: (u16, u16)) -> Vec<u8> {
    [b"\x1b[?997;1n".as_slice(), &silent_probe_reply(cell)].concat()
}

pub const LIMIT: Duration = Duration::from_secs(60);
const _: () = assert!(LIMIT.as_secs() >= 60, "a loaded machine needs it, and a passing run never waits this long");

pub fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    let mut from = 0;
    while let Some(i) = hay[from..].iter().position(|&b| b == needle[0]) {
        if hay[from + i..].starts_with(needle) {
            return Some(from + i);
        }
        from += i + 1;
    }
    None
}

pub fn wait_for(out: &Mutex<Vec<u8>>, from: usize, needle: &[u8]) -> usize {
    until_some(&format!("no {:?} in the output", String::from_utf8_lossy(needle)), || {
        let out = out.lock().unwrap();
        let at = find(&out[from..], needle);
        if at.is_none() {
            died(&out);
        }
        Some(from + at?)
    })
}

/// A debug build panics when its state is wrong, and that says more than a timeout.
pub fn died(out: &[u8]) {
    // Only the end: a search of megabytes of pictures at each poll takes seconds.
    let out = &out[out.len().saturating_sub(1 << 14)..];
    if let Some(at) = find(out, b"panicked at") {
        let why: String = String::from_utf8_lossy(&out[at..]).chars().take(400).collect();
        panic!("mdd {why}");
    }
}

pub struct Viewer {
    pub child: Process,
    pub tty: Keys,
    pub out: Arc<Mutex<Vec<u8>>>,
}

pub struct Process {
    child: std::process::Child,
    /// Removed at the end, unless the test named it.
    trace: Option<PathBuf>,
}

impl Process {
    pub fn new(child: std::process::Child) -> Process {
        Process { child, trace: None }
    }
}

impl std::ops::Deref for Process {
    type Target = std::process::Child;
    fn deref(&self) -> &Self::Target {
        &self.child
    }
}

impl std::ops::DerefMut for Process {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.child
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(trace) = &self.trace {
            let _ = std::fs::remove_file(trace);
        }
    }
}

pub struct Keys {
    tty: std::fs::File,
    out: Arc<Mutex<Vec<u8>>>,
    /// How many bytes the viewer got, with the terminal's own answers.
    sent: Arc<AtomicUsize>,
    trace: PathBuf,
    /// The length of the trace before this run.
    old: usize,
    ended: Arc<AtomicBool>,
}

impl Keys {
    /// Waits until the viewer took everything typed and has nothing left to do.
    pub fn settle(&self) {
        self.reaches("mark at rest");
    }

    /// `settle`, and the last notice is gone and the tiles are in their final form, so no more output comes by itself.
    pub fn idle(&self) -> usize {
        self.reaches("mark idle");
        self.out.lock().unwrap().len()
    }

    fn reaches(&self, state: &str) {
        let end = Instant::now() + LIMIT;
        while !self.is(state) {
            let log = std::fs::read_to_string(&self.trace).unwrap_or_default();
            let last: Vec<&str> = log.lines().rev().take(12).collect();
            assert!(Instant::now() < end, "not {state:?} with {} bytes typed. The last lines of the trace, newest first:\n{}", self.sent.load(Ordering::SeqCst), last.join("\n"));
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn is(&self, state: &str) -> bool {
        let read = self.out.lock().unwrap();
        died(&read);
        let log = std::fs::read_to_string(&self.trace).unwrap_or_default();
        let Some(at) = log.get(self.old..).and_then(|l| l.rfind(state)).map(|i| self.old + i) else { return false };
        let mut lines = log[at..].lines();
        let mark = lines.next().unwrap_or_default();
        let count = |k: &str| mark.split_once(k).and_then(|(_, n)| n.split(' ').next()?.parse::<usize>().ok());
        // A later line means the viewer went on, unless a thread that it never waits for wrote it.
        let aside = |l: &str| ["mark idle", "mark sweep started", "mark swept", "mark fonts read"].iter().any(|m| l.contains(m));
        count("taken=") >= Some(self.sent.load(Ordering::SeqCst)) && count("wrote=").is_some_and(|n| read.len() >= n) && !lines.any(|l| l.contains(" key ") || l.contains(" mark ") && !aside(l))
    }

    /// Waits until every program on this terminal has closed it, so all output has come.
    pub fn closed(&self) {
        until("a program still holds the terminal", || self.ended.load(Ordering::SeqCst));
    }

    pub fn let_a_double_click_pass(&self) {
        self.settle();
        std::thread::sleep(Duration::from_millis(450));
    }

    pub fn hold(&mut self, key: &[u8], times: usize) {
        for _ in 0..times {
            self.write_all(key).unwrap();
            std::thread::sleep(Duration::from_millis(15));
        }
    }
}

pub fn until_some<T>(what: &str, mut find: impl FnMut() -> Option<T>) -> T {
    let end = Instant::now() + LIMIT;
    loop {
        if let Some(found) = find() {
            return found;
        }
        assert!(Instant::now() < end, "{what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub fn until(what: &str, mut holds: impl FnMut() -> bool) {
    until_some(what, || holds().then_some(()));
}

impl Write for Keys {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let sent = self.tty.write(bytes);
        self.sent.fetch_add(*sent.as_ref().unwrap_or(&0), Ordering::SeqCst);
        if sent.is_err() {
            // The output that says why may still be on its way.
            std::thread::sleep(Duration::from_millis(200));
            died(&self.out.lock().unwrap());
        }
        sent
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.tty.flush()
    }
}

pub const GFM: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/gfm.md");

/// A cache root for the app under test, so tests never write to the real one.
pub fn test_cache() -> std::path::PathBuf {
    std::env::temp_dir().join("mddog-test-cache")
}

pub fn open(file: &str, cols: u16, env: &[(&str, &str)]) -> Viewer {
    launch(file, cols, env, false)
}

pub fn launch(file: &str, cols: u16, env: &[(&str, &str)], job: bool) -> Viewer {
    start(&[file], None, cols, env, job)
}

pub fn start(args: &[&str], dir: Option<&std::path::Path>, cols: u16, env: &[(&str, &str)], job: bool) -> Viewer {
    start_exe(env!("CARGO_BIN_EXE_mdd").as_ref(), args, dir, cols, (18, 38), env, job)
}

pub fn start_exe(exe: &std::path::Path, args: &[&str], dir: Option<&std::path::Path>, cols: u16, cell: (u16, u16), env: &[(&str, &str)], job: bool) -> Viewer {
    start_replying(exe, args, dir, cols, cell, probe_reply(cell), env, job)
}

#[expect(clippy::too_many_arguments, reason = "a test helper; each caller sets a different mix")]
pub fn start_replying(exe: &std::path::Path, args: &[&str], dir: Option<&std::path::Path>, cols: u16, cell: (u16, u16), reply: Vec<u8>, env: &[(&str, &str)], job: bool) -> Viewer {
    let size = libc::winsize { ws_row: 40, ws_col: cols, ws_xpixel: cols * cell.0, ws_ypixel: 40 * cell.1 };
    start_sized(exe, args, dir, size, reply, env, job)
}

/// Serializes `openpty` calls: macOS `openpty` uses `ptsname`'s process-global static buffer and is not thread-safe.
static OPENPTY: Mutex<()> = Mutex::new(());

pub fn start_sized(exe: &std::path::Path, args: &[&str], dir: Option<&std::path::Path>, mut size: libc::winsize, reply: Vec<u8>, env: &[(&str, &str)], job: bool) -> Viewer {
    let (mut master, mut slave) = (0, 0);
    {
        let _guard = OPENPTY.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // SAFETY: each pointer is a valid out-pointer or null, which openpty allows for the name and termios.
        let mut open = || unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), &raw mut size) } == 0;
        // macOS sometimes gives ENXIO, and a second try works.
        assert!(open() || open(), "{}", std::io::Error::last_os_error());
    }
    // SAFETY: openpty returned a new fd that nothing else owns.
    let slave = unsafe { OwnedFd::from_raw_fd(slave) };
    static RUN: AtomicUsize = AtomicUsize::new(0);
    let given = env.iter().find(|(k, _)| *k == "MDDOG_TRACE").map(|(_, v)| PathBuf::from(v));
    let own_trace = given.is_none();
    let trace = given.unwrap_or_else(|| std::env::temp_dir().join(format!("mddog-test-{}-{}.log", std::process::id(), RUN.fetch_add(1, Ordering::SeqCst))));
    // Marks of an earlier run would count for this one.
    let old = std::fs::read_to_string(&trace).unwrap_or_default().len();
    if let Some((_, config)) = env.iter().find(|(k, _)| *k == "XDG_CONFIG_HOME") {
        let dir = std::path::Path::new(config).join("mddog");
        let text = std::fs::read_to_string(dir.join("config.toml")).unwrap_or_default();
        let unknown = mddog::config::parse(&text, &dir).map(|c| c.unknown).unwrap_or_default();
        assert!(unknown.iter().all(|k| k == "future_key"), "mdd ignores {unknown:?}, so the test doesn't test it");
    }
    let mut cmd = Command::new(exe);
    if let Some(d) = dir {
        cmd.current_dir(d);
    }
    cmd.args(args)
        .env("TERM_PROGRAM", "herdr")
        // The terminal running the tests may be one the viewer refuses.
        .env_remove("TMUX")
        .env_remove("ZELLIJ")
        .env("MDDOG_CACHE_DIR", test_cache())
        .env_remove("OSC7577_TOKEN")
        // Over SSH, `open_links = "auto"` leaves links to the terminal, so a test run over SSH sees what a local one does.
        .env_remove("SSH_CONNECTION")
        .env_remove("SSH_CLIENT")
        .env_remove("SSH_TTY")
        .env_remove("HC_TERMINAL_ID")
        // iTerm2 sets it, and behind an unknown XTVERSION answer it names the terminal that opens links.
        .env_remove("LC_TERMINAL")
        .env_remove("VISUAL")
        .env_remove("MDDOG_SCALE")
        .env_remove("MDDOG_DISPLAY_SCALE")
        .env("MDDOG_TRACE", &trace)
        .envs(env.iter().copied())
        .stdin(Stdio::from(slave.try_clone().unwrap()))
        .stdout(Stdio::from(slave.try_clone().unwrap()))
        .stderr(Stdio::from(slave));
    // SAFETY: the hook makes only async-signal-safe calls, and run_as_job runs in the forked child as it requires.
    unsafe {
        cmd.pre_exec(move || {
            libc::setsid();
            libc::ioctl(0, libc::TIOCSCTTY as _, 0);
            if job {
                run_as_job();
            }
            Ok(())
        });
    }
    let child = cmd.spawn().unwrap();
    // SAFETY: openpty returned a new fd that nothing else owns.
    let tty = unsafe { std::fs::File::from_raw_fd(master) };
    let out = Arc::new(Mutex::new(Vec::new()));
    let sent = Arc::new(AtomicUsize::new(0));
    let ended = Arc::new(AtomicBool::new(false));
    let over = ended.clone();
    let (reader, mut writer, seen, answers) = (tty.try_clone().unwrap(), tty.try_clone().unwrap(), out.clone(), sent.clone());
    std::thread::spawn(move || {
        // The read fails once the viewer and everything it started have closed the terminal.
        let mut reader = reader;
        let mut buf = vec![0; 1 << 16];
        let mut answered = false;
        while let Ok(n @ 1..) = reader.read(&mut buf) {
            let mut all = seen.lock().unwrap();
            all.extend_from_slice(&buf[..n]);
            if !answered && find(&all, b"\x1b[c").is_some() {
                answered = true;
                let queries = ["i=4001,", "i=4002,", "i=4003,"];
                if let Some(q) = queries.iter().find(|q| find(&all, q.as_bytes()).is_some() && find(&reply, q.replace(',', ";").as_bytes()).is_none()) {
                    all.extend_from_slice(format!("panicked at the test's terminal: it doesn't answer the query {q}").as_bytes());
                }
                answers.fetch_add(reply.len(), Ordering::SeqCst);
                writer.write_all(&reply).unwrap();
            }
        }
        over.store(true, Ordering::SeqCst);
    });

    Viewer { child: Process { child, trace: own_trace.then(|| trace.clone()) }, tty: Keys { tty, out: out.clone(), sent, trace, old, ended }, out }
}

/// Waits out the first 500 ms of `mdd`, which takes a new size in them for the window settling and not for a font zoom.
pub fn resize(tty: &Keys, size: libc::winsize) {
    let up = until_some("mdd never came to rest", || {
        died(&tty.out.lock().unwrap());
        let log = std::fs::read_to_string(&tty.trace).unwrap_or_default();
        log.get(tty.old..)?.lines().find(|l| l.contains("mark at rest"))?.split(' ').next()?.parse::<f64>().ok()
    });
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64() * 1000.0;
    std::thread::sleep(Duration::from_secs_f64((up + 500.0 - now).max(0.0) / 1000.0));
    // SAFETY: TIOCSWINSZ reads one winsize through the pointer, and tty is open.
    assert_eq!(unsafe { libc::ioctl(tty.tty.as_raw_fd(), libc::TIOCSWINSZ, &size) }, 0);
}

pub fn signal(pid: i32, sig: i32) {
    // SAFETY: kill takes plain integers and touches no memory.
    unsafe { libc::kill(pid, sig) };
}

/// Acts as a small job-control shell. The kernel drops SIGTSTP for an orphaned
/// process group, and a session leader's group is one, so the viewer runs in
/// its own foreground group under this process, as it does under a real shell.
/// This process copies the viewer's stops and exit status, so the test can
/// `waitpid` it as if it were the viewer.
///
/// # Safety
///
/// Call only from a `pre_exec` hook, in the forked child before exec. It forks again and
/// never returns in the parent.
unsafe fn run_as_job() {
    // SAFETY: only async-signal-safe libc calls on plain integers and local out-pointers; the caller is a forked child.
    unsafe {
        let pid = libc::fork();
        if pid == 0 {
            libc::setpgid(0, 0);
            let mut ttou: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut ttou);
            libc::sigaddset(&mut ttou, libc::SIGTTOU);
            libc::sigprocmask(libc::SIG_BLOCK, &ttou, std::ptr::null_mut());
            libc::tcsetpgrp(0, libc::getpid());
            libc::sigprocmask(libc::SIG_UNBLOCK, &ttou, std::ptr::null_mut());
            return;
        }
        // Closes spawn's exec-error pipe, or spawn waits for this process to exit.
        for fd in 3..1024 {
            libc::close(fd);
        }
        let mut st = 0;
        loop {
            if libc::waitpid(pid, &mut st, libc::WUNTRACED) < 0 {
                continue;
            }
            if libc::WIFSTOPPED(st) {
                libc::kill(libc::getpid(), libc::SIGSTOP);
                libc::kill(pid, libc::SIGCONT);
            } else if libc::WIFEXITED(st) {
                libc::_exit(libc::WEXITSTATUS(st));
            } else {
                libc::_exit(128 + libc::WTERMSIG(st));
            }
        }
    }
}

/// Whether it ended well, once it ends.
pub fn exits(child: &mut std::process::Child) -> bool {
    until_some("mdd did not exit", || child.try_wait().unwrap()).success()
}

/// A pass on a slow machine proves less, but nothing fails there.
pub fn keeps_running(child: &mut std::process::Child) -> bool {
    std::thread::sleep(Duration::from_millis(1500));
    child.try_wait().unwrap().is_none()
}
