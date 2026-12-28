//! One terminal stream: the viewer on its pty, and the bytes between it and Rex.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::{Block, KILL_AFTER, LIVE, Out, PIPES, Size, lock, reap, signal, stop};
use crate::{resume, term};

// Frames from Rex on the terminal stream: a type byte, a big-endian u32 length, and the payload.
const INPUT: u8 = 1;
const RESIZE: u8 = 2;
const MAX_FRAME: u32 = 4 << 20;

/// How long a viewer's output is still read after it exits, in case something it started holds the pty.
const DRAIN: Duration = Duration::from_millis(500);

/// Held from `openpty` to `exec`, so no viewer inherits another's pty and keeps its stream open. It also covers
/// sockets that macOS can't open close-on-exec in one step.
static SPAWN: Mutex<()> = Mutex::new(());

pub(super) struct Terminal {
    pub(super) block: Block,
    pub(super) block_id: String,
    pub(super) stream: u64,
    pub(super) env: Vec<String>,
    pub(super) out: Out,
}

impl Terminal {
    /// Runs viewers on the stream until one quits. Returns the bytes sent, and why the last viewer failed.
    pub(super) fn serve(&self, endpoint: &Path, token: &[u8]) -> (u64, Option<String>) {
        let mut count = 0;
        let failed = self.stream_to(endpoint, token, &mut count).err();
        (count, failed)
    }

    fn stream_to(&self, endpoint: &Path, token: &[u8], count: &mut u64) -> Result<(), String> {
        let fail = |what: &str, e: std::io::Error| format!("can't {what}: {}", crate::error::io(&e));
        let (mut sock, frames) = {
            let _held = lock(&SPAWN);
            let sock = UnixStream::connect(endpoint).map_err(|e| fail("connect to Rex", e))?;
            let frames = sock.try_clone().map_err(|e| fail("connect to Rex", e))?;
            (sock, frames)
        };
        sock.write_all(&[&[1], token].concat()).map_err(|e| fail("open the stream", e))?;
        self.read_frames(frames);
        let result = loop {
            let secret = secret().map_err(|e| fail("make a token", e))?;
            let (child, pty) = {
                let mut s = lock(&self.block);
                if s.stream != self.stream || s.closed {
                    break Ok(());
                }
                (s.again, s.stopped) = (false, false);
                let (child, pty) = match spawn(s.path.as_deref(), s.size, &self.env, &secret) {
                    Ok(started) => started,
                    Err(e) => {
                        let why = fail(&format!("start {}", term::printable(resume::program_name())), e);
                        let line = format!("mdd: {why}\r\n");
                        if sock.write_all(line.as_bytes()).is_ok() {
                            *count += line.len() as u64;
                        }
                        break Err(why);
                    }
                };
                let pty = Arc::new(pty);
                (s.pid, s.pty) = (i32::try_from(child.id()).ok(), Some(pty.clone()));
                (child, pty)
            };
            let (status, broken) = self.copy(child, &pty, &mut sock, &secret, count);
            let mut s = lock(&self.block);
            if s.stream != self.stream {
                break Ok(());
            }
            (s.pid, s.pty) = (None, None);
            if s.again && !broken {
                continue;
            }
            break match status.code() {
                _ if s.stopped || broken || status.success() => Ok(()),
                Some(code) => Err(format!("mdd exited with status {code}")),
                None => Err(format!("mdd was stopped by signal {}", status.signal().unwrap_or(0))),
            };
        };
        let _ = sock.shutdown(std::net::Shutdown::Write);
        result
    }

    /// Copies the viewer's output to Rex until it exits. The flag is set when Rex stopped taking it.
    fn copy(&self, mut child: Child, pty: &File, sock: &mut UnixStream, secret: &str, count: &mut u64) -> (ExitStatus, bool) {
        let mut reports = Reports { token: secret.into(), held: Vec::new() };
        let mut buf = vec![0; 1 << 16];
        let (mut status, mut broken, mut ended, mut stopping) = (None, false, false, None);
        loop {
            let wait = if status.is_some() { 0 } else { 100 };
            if !ended && ready(pty, libc::POLLIN, wait) {
                match (&mut &*pty).read(&mut buf) {
                    Ok(n @ 1..) => {
                        if !broken && sock.write_all(&buf[..n]).is_ok() {
                            *count += n as u64;
                            self.saw(reports.feed(&buf[..n]));
                        } else if !broken {
                            // Keep reading, so the viewer can't block on its way out.
                            broken = true;
                            stop_if(&self.block, self.stream);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    // Linux gives EIO once the viewer closes its side, and macOS an end of file.
                    _ => ended = true,
                }
            } else if let Some((done, _)) = status {
                return (done, broken);
            } else if ended {
                std::thread::sleep(Duration::from_millis(10));
            }
            if let Some((done, at)) = status {
                if ended || Instant::now().duration_since(at) > DRAIN {
                    return (done, broken);
                }
            } else if let Some(done) = reap(&mut child) {
                status = Some((done, Instant::now()));
            } else {
                let asked = {
                    let s = lock(&self.block);
                    s.stream != self.stream || s.stopped
                };
                if asked && stopping.get_or_insert_with(Instant::now).elapsed() > KILL_AFTER {
                    signal(child.id().cast_signed(), libc::SIGKILL);
                }
            }
        }
    }

    /// Saves the file a resume report names, and has Rex snapshot the block.
    fn saw(&self, path: Option<PathBuf>) {
        let Some(path) = path else { return };
        let mut s = lock(&self.block);
        // A report from a viewer that `open` is replacing names the old file.
        if s.stream != self.stream || s.again || s.path.as_ref() == Some(&path) {
            return;
        }
        s.path = Some(path);
        drop(s);
        self.out.checkpoint(&self.block_id);
    }

    /// Passes Rex's input and resizes to the running viewer, on its own thread.
    fn read_frames(&self, mut frames: UnixStream) {
        let (block, stream) = (self.block.clone(), self.stream);
        std::thread::spawn(move || {
            while let Some((kind, body)) = frame(&mut frames) {
                let mut s = lock(&block);
                if s.stream != stream {
                    break;
                }
                match kind {
                    INPUT => {
                        let pty = s.pty.clone();
                        drop(s);
                        if let Some(pty) = pty {
                            let _ = (&mut &*pty).write_all(&body);
                        }
                    }
                    RESIZE => {
                        let Some(size) = resize(&body) else { continue };
                        s.size = size;
                        if let Some(pty) = &s.pty {
                            let ws = size.winsize();
                            // SAFETY: the pty is open, and TIOCSWINSZ reads one winsize.
                            unsafe { libc::ioctl(pty.as_raw_fd(), libc::TIOCSWINSZ, &raw const ws) };
                        }
                    }
                    _ => {}
                }
            }
            // Rex closed the stream, as `data.cancel` does.
            let mut s = lock(&block);
            if s.stream == stream {
                (s.closed, s.again) = (true, false);
                stop(&mut s);
            }
        });
    }
}

fn stop_if(block: &Block, stream: u64) {
    let mut s = lock(block);
    if s.stream == stream {
        s.again = false;
        stop(&mut s);
    }
}

pub(super) fn ready(file: &File, events: libc::c_short, timeout_ms: i32) -> bool {
    let mut fd = libc::pollfd { fd: file.as_raw_fd(), events, revents: 0 };
    // SAFETY: poll reads and writes the one pollfd.
    unsafe { libc::poll(&raw mut fd, 1, timeout_ms) > 0 }
}

/// A token for one viewer's resume reports.
fn secret() -> std::io::Result<String> {
    let mut bytes = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(resume::base64(&bytes))
}

fn spawn(path: Option<&Path>, size: Size, env: &[String], secret: &str) -> std::io::Result<(Child, File)> {
    let _held = lock(&SPAWN);
    let (mut master, mut slave) = (-1, -1);
    let ws = size.winsize();
    // SAFETY: both ints and the winsize outlive the call, and a null name and termios ask for the defaults.
    let opened = unsafe { libc::openpty(&raw mut master, &raw mut slave, std::ptr::null_mut(), std::ptr::null_mut(), (&raw const ws).cast_mut()) };
    if opened != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: openpty returned two new descriptors that nothing else owns.
    let (master, slave) = unsafe { (File::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
        // SAFETY: F_SETFD takes plain integers on a descriptor that is open.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    // The path `rex.plugin` gave, not `current_exe`, which an upgrade leaves naming a deleted file.
    let mut cmd = Command::new(resume::program_name());
    if let Some(p) = path {
        cmd.args([OsStr::new("--"), p.as_os_str()]);
    }
    if let Some(home) = std::env::var_os("HOME").filter(|h| Path::new(h).is_dir()) {
        cmd.current_dir(home);
    }
    cmd.envs(env.iter().filter_map(|kv| kv.split_once('=')).filter(|(k, _)| !k.is_empty()));
    cmd.env("TERM_PROGRAM", "rex").env("OSC7577_TOKEN", secret).env_remove(PIPES).env_remove("TMUX").env_remove("ZELLIJ");
    cmd.stdin(Stdio::from(slave.try_clone()?)).stdout(Stdio::from(slave.try_clone()?)).stderr(Stdio::from(slave));
    // SAFETY: the hook makes only async-signal-safe calls.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.spawn()?;
    lock(&LIVE).push(child.id().cast_signed());
    Ok((child, master))
}

/// The next frame from Rex, or None at the end of the stream. A frame over the limit is read past, not kept.
fn frame(r: &mut impl Read) -> Option<(u8, Vec<u8>)> {
    loop {
        let mut head = [0; 5];
        r.read_exact(&mut head).ok()?;
        let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]);
        if len > MAX_FRAME {
            if std::io::copy(&mut r.by_ref().take(len.into()), &mut std::io::sink()).ok()? < len.into() {
                return None;
            }
            continue;
        }
        let mut body = vec![0; len as usize];
        r.read_exact(&mut body).ok()?;
        return Some((head[0], body));
    }
}

fn resize(body: &[u8]) -> Option<Size> {
    let body: &[u8; 16] = body.try_into().ok()?;
    let n = |i: usize| u32::from_be_bytes([body[i], body[i + 1], body[i + 2], body[i + 3]]);
    Some(Size { cols: n(0), rows: n(4), cell_w: n(8), cell_h: n(12) })
}

/// Finds resume reports in a viewer's output.
struct Reports {
    token: String,
    /// The start of a report that the next output may finish.
    held: Vec<u8>,
}

impl Reports {
    /// The file or folder the last valid report in `bytes` names.
    fn feed(&mut self, bytes: &[u8]) -> Option<PathBuf> {
        self.held.extend_from_slice(bytes);
        let prefix = resume::OSC.as_bytes();
        let (mut found, mut at, mut keep) = (None, 0, None);
        while let Some(start) = self.held[at..].windows(prefix.len()).position(|w| w == prefix).map(|i| at + i) {
            let rest = &self.held[start..];
            at = start + prefix.len();
            match rest[prefix.len()..].iter().position(|&b| b == 0x1b).map(|i| prefix.len() + i + 2) {
                Some(end) if end <= rest.len() => {
                    let argv = std::str::from_utf8(&rest[..end]).ok().filter(|_| end <= resume::LIMIT).and_then(|seq| resume::read(seq, &self.token));
                    if let Some(path) = argv.and_then(|mut a| a.pop()).map(PathBuf::from).filter(|p| p.is_absolute()) {
                        found = Some(path);
                    }
                }
                _ if rest.len() < resume::LIMIT => {
                    keep = Some(start);
                    break;
                }
                _ => {}
            }
        }
        // With no report under way, the end can still be the start of one.
        let keep = keep.unwrap_or_else(|| self.held.len().saturating_sub(prefix.len() - 1).max(at));
        self.held.drain(..keep);
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "dummy-token-replace-me";

    #[test]
    fn a_token_and_frames_from_a_real_stream() {
        assert_eq!(resume::decode("u-YpRQ3-LP1RNlqw7lFTuw").as_deref(), Some(&b"\xbb\xe6)E\r\xfe,\xfdQ6Z\xb0\xeeQS\xbb"[..]));
        let mut r = &b"\x03\x00\x00\x00\x01\x00\x02\x00\x00\x00\x10\x00\x00\x002\x00\x00\x00\t\x00\x00\x00\n\x00\x00\x00\x14"[..];
        assert_eq!(frame(&mut r), Some((3, vec![0])));
        let (kind, body) = frame(&mut r).unwrap_or_default();
        assert_eq!((kind, resize(&body)), (RESIZE, Some(Size { cols: 50, rows: 9, cell_w: 10, cell_h: 20 })));
        assert_eq!(frame(&mut r), None);
    }

    #[test]
    fn a_short_frame_ends_the_stream_and_an_oversized_one_is_skipped() {
        assert_eq!(frame(&mut &b"\x01\x00\x00"[..]), None);
        assert_eq!(frame(&mut &b"\x01\x00\x00\x00\x05abc"[..]), None);
        assert_eq!(frame(&mut &b"\x01\xff\xff\xff\xff"[..]), None);
        let big = [&[1][..], &(MAX_FRAME + 1).to_be_bytes(), &vec![0; MAX_FRAME as usize + 1], b"\x01\x00\x00\x00\x01q"].concat();
        assert_eq!(frame(&mut &big[..]), Some((INPUT, b"q".to_vec())));
        assert_eq!(resize(&[0; 15]), None);
    }

    #[test]
    fn a_window_size_saturates() {
        let ws = Size { cols: 100_000, rows: 40, cell_w: u32::MAX, cell_h: 20 }.winsize();
        assert_eq!((ws.ws_col, ws.ws_row, ws.ws_xpixel, ws.ws_ypixel), (u16::MAX, 40, u16::MAX, 800));
    }

    fn report(path: &str, token: &str) -> Vec<u8> {
        resume::report(7, 1, &["/bin/mdd", path], token).unwrap_or_default().into_bytes()
    }

    fn reports() -> Reports {
        Reports { token: TOKEN.into(), held: Vec::new() }
    }

    #[test]
    fn a_report_is_found_split_at_every_byte() {
        let stream = [b"before\x1b[31m".as_slice(), &report("/tmp/a.md", TOKEN), b"after\x1b]0;t\x07"].concat();
        for at in 0..=stream.len() {
            let mut r = reports();
            let found = [r.feed(&stream[..at]), r.feed(&stream[at..])].into_iter().flatten().collect::<Vec<_>>();
            assert_eq!(found, [PathBuf::from("/tmp/a.md")], "split at {at}");
        }
        let mut r = reports();
        let found: Vec<PathBuf> = stream.iter().filter_map(|&b| r.feed(&[b])).collect();
        assert_eq!(found, [PathBuf::from("/tmp/a.md")]);
    }

    #[test]
    fn the_last_valid_report_wins() {
        let two = [report("/tmp/a.md", TOKEN), report("/tmp/b.md", TOKEN), report("/tmp/c.md", "another"), resume::clear(7, 1, TOKEN).into_bytes()].concat();
        assert_eq!(reports().feed(&two), Some(PathBuf::from("/tmp/b.md")));
    }

    #[test]
    fn a_report_that_never_ends_is_forgotten() {
        let mut r = reports();
        assert_eq!(r.feed(resume::OSC.as_bytes()), None);
        for _ in 0..100 {
            assert_eq!(r.feed(&[b'a'; 1000]), None);
            assert!(r.held.len() < resume::LIMIT, "{}", r.held.len());
        }
        assert_eq!(r.feed(&report("/tmp/a.md", TOKEN)), Some(PathBuf::from("/tmp/a.md")));
        let mut r = reports();
        let unterminated = [resume::OSC.as_bytes(), b"pid=1", &report("/tmp/a.md", TOKEN)].concat();
        assert_eq!(r.feed(&unterminated), Some(PathBuf::from("/tmp/a.md")));
    }
}
