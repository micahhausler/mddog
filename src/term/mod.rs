pub mod kitty;
pub mod screen;

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use unicode_width::UnicodeWidthStr;

/// Held for each whole write to the terminal, so writes from two threads never mix their bytes.
static WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub struct Tty {
    out: File,
    saved: Option<libc::termios>,
    pub fd: i32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Size {
    pub cols: u16,
    pub rows: u16,
    pub xpix: u16,
    pub ypix: u16,
}

impl Size {
    /// The cell in pixels. Warp fills the window's pixel size in points, so a cell under 7 px wide per unit of
    /// `scale` is taken as points and scaled up. A zoomed-out font can be that small too, so `Probe::cell_px`
    /// skips this guess when the terminal answered `CSI 16 t`, which Warp ignores.
    pub fn cell_px(&self, scale: f64) -> Option<(u32, u32)> {
        let cols = u32::from(self.cols);
        let guess = cols > 0 && f64::from(u32::from(self.xpix) / cols) < 7.0 * scale;
        self.cell_px_in(if guess { scale } else { 1.0 })
    }

    /// Whether the size says nothing yet about the pane: no pixels, or under Rex the 80x24 cells at 640x384 px that
    /// it gives a block opened from its CLI until a window shows it.
    pub fn unknown(&self, rex: bool) -> bool {
        self.xpix == 0 || self.ypix == 0 || (rex && *self == Size { cols: 80, rows: 24, xpix: 640, ypix: 384 })
    }

    pub fn stand_in(&self, rex: bool) -> bool {
        self.unknown(rex) || (rex && u32::from(self.xpix) == u32::from(self.cols) * 8 && u32::from(self.ypix) == u32::from(self.rows) * 16)
    }

    /// The cell, with the window's pixel size taken as `unit` device pixels each.
    fn cell_px_in(self, unit: f64) -> Option<(u32, u32)> {
        let (cols, rows) = (u32::from(self.cols), u32::from(self.rows));
        let (x, y) = ((f64::from(self.xpix) * unit) as u32, (f64::from(self.ypix) * unit) as u32);
        let (w, h) = (x.checked_div(cols)?, y.checked_div(rows)?);
        (w > 0 && h > 0).then_some((w, h))
    }
}

/// The cell to assume when the terminal reports no pixel size: 8 by 16 CSS px.
pub fn fallback_cell(scale: f64) -> (u32, u32) {
    ((8.0 * scale) as u32, (16.0 * scale) as u32)
}

pub fn rex_by_env() -> bool {
    std::env::var("TERM_PROGRAM").as_deref() == Ok("rex")
}

/// herdr, by the environment alone, for a run that can't ask the terminal.
pub fn herdr_by_env() -> bool {
    std::env::var("TERM_PROGRAM").as_deref() == Ok("herdr")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    Tmux,
    Zellij,
    Warp,
    Otty,
}

/// Where mddog can't show the page, found before anything goes to the terminal: a tmux without images takes the
/// probe's graphics query as the pane's title. `var` looks up an environment variable, and `tmux_images` asks
/// tmux whether it passes images on.
pub fn refused_by_env(var: impl Fn(&str) -> Option<std::ffi::OsString>, tmux_images: impl FnOnce() -> bool) -> Option<Refused> {
    if var("TMUX").is_some() && !tmux_images() {
        Some(Refused::Tmux)
    } else if var("ZELLIJ").is_some() {
        Some(Refused::Zellij)
    } else if var("TERM_PROGRAM").is_some_and(|t| t == "WarpTerminal") {
        // Not Warp's own `WARP_*` variables: a herdr server keeps the ones from the terminal it started in, so
        // they would refuse Ghostty attached to a herdr first started in Warp.
        Some(Refused::Warp)
    } else if var("TERM_PROGRAM").is_some_and(|t| t == "otty") {
        Some(Refused::Otty)
    } else {
        None
    }
}

const TMUX_IMAGES_QUERY: &str = "#{image_support} #{client_created} #{client_termfeatures}";
/// How long tmux gets to answer before mddog takes it as a tmux without images, so a stuck server can't hang startup.
const TMUX_QUERY_WAIT: Duration = Duration::from_secs(1);
/// How long after its terminal attaches tmux can still learn that the terminal shows Kitty graphics: tmux's own
/// 5 s query timeout, which starts at attach, plus a second because `client_created` is in whole seconds. tmux
/// asks the terminal only after the command that opened it is done, so `tmux new mdd` can ask before the answer
/// is in.
const TMUX_FEATURES_WINDOW: u64 = 6;
const TMUX_FEATURES_POLL: Duration = Duration::from_millis(50);

#[derive(Debug, PartialEq, Eq)]
enum TmuxImages {
    Yes,
    No,
    /// Built with images, and the terminal attached too recently for tmux to have heard whether it shows Kitty
    /// graphics.
    NotYet,
}

/// Whether the tmux this runs in passes Kitty images on to its terminal, asked of tmux itself so nothing goes to
/// the terminal first.
pub fn tmux_shows_images() -> bool {
    let until = Instant::now() + Duration::from_secs(TMUX_FEATURES_WINDOW + 1);
    let mut pending = false;
    loop {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let failed = if pending { TmuxImages::NotYet } else { TmuxImages::No };
        let answer = ask_tmux().as_deref().map_or(failed, |r| tmux_report(r, now));
        pending |= answer == TmuxImages::NotYet;
        match answer {
            TmuxImages::Yes => return true,
            TmuxImages::No => return false,
            TmuxImages::NotYet if Instant::now() >= until => return false,
            TmuxImages::NotYet => std::thread::sleep(TMUX_FEATURES_POLL),
        }
    }
}

fn ask_tmux() -> Option<String> {
    use std::process::{Command, Stdio};
    let mut child = Command::new("tmux").args(["display-message", "-p", TMUX_IMAGES_QUERY]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let until = Instant::now() + TMUX_QUERY_WAIT;
    while matches!(child.try_wait(), Ok(None)) {
        if Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let out = child.wait_with_output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Reads tmux's answer to `TMUX_IMAGES_QUERY` at `now`, in seconds since the epoch. tmux lists `kittygraphics`
/// for a Kitty terminal even when it was built without images, so both parts must say yes.
fn tmux_report(report: &str, now: u64) -> TmuxImages {
    let mut parts = report.trim().splitn(3, ' ');
    let (support, created, features) = (parts.next().unwrap_or(""), parts.next().and_then(|c| c.parse::<u64>().ok()), parts.next().unwrap_or(""));
    if support != "1" {
        TmuxImages::No
    } else if features.split(',').any(|f| f == "kittygraphics") {
        TmuxImages::Yes
    } else if created.is_some_and(|c| now < c.saturating_add(TMUX_FEATURES_WINDOW)) {
        TmuxImages::NotYet
    } else {
        TmuxImages::No
    }
}

#[derive(Debug, Default, Clone)]
pub struct Probe {
    pub cell: Option<(u16, u16)>,
    pub version: String,
    pub kitty_shm: bool,
    pub kitty_temp: bool,
    pub kitty_direct: bool,
    pub tmux: bool,
    pub ghostty_app: bool,
    pub sync: bool,
    pub pixel_mouse: bool,
    pub dark: Option<bool>,
    pub background: bool,
    pub answered: bool,
}

impl Probe {
    pub fn no_graphics(&self) -> bool {
        self.answered && !(self.kitty_direct || self.kitty_shm || self.kitty_temp)
    }

    /// The cell in device pixels: from the window's size, else the probe's answer, else a default. The window
    /// comes first because iTerm2 answers `CSI 16 t` in points, and the window's size follows a font change.
    /// Every terminal that answers `CSI 16 t` gives its window in device pixels, so then the window is not
    /// taken as points, however small the font.
    pub fn cell_px(&self, size: Size, scale: f64) -> (u32, u32) {
        let probed = self.cell.filter(|&(w, h)| w > 0 && h > 0).map(|(w, h)| (u32::from(w), u32::from(h)));
        let window = if probed.is_some() { size.cell_px_in(1.0) } else { size.cell_px(scale) };
        window.or(probed).unwrap_or_else(|| fallback_cell(scale))
    }

    pub fn medium(&self) -> kitty::Medium {
        if self.kitty_shm {
            kitty::Medium::Shm
        } else if self.kitty_temp {
            kitty::Medium::Temp
        } else if self.tmux {
            kitty::Medium::Zlib
        } else {
            kitty::Medium::Direct
        }
    }

    pub fn herdr(&self) -> bool {
        self.version.starts_with("libghostty") || herdr_by_env()
    }

    pub fn kitty(&self) -> Option<(u32, u32)> {
        let mut parts = self.version.strip_prefix("kitty(")?.split(['.', ')']).map(|n| n.parse().unwrap_or(0));
        Some((parts.next().unwrap_or(0), parts.next().unwrap_or(0)))
    }

    pub fn iterm2(&self) -> bool {
        self.version.starts_with("iTerm2")
    }

    /// Ghostty shows kitty image pixels as Display P3 but cell colors as sRGB, unless `window-colorspace = display-p3`.
    pub fn ghostty(&self) -> bool {
        self.version.starts_with("ghostty")
    }

    pub fn otty(&self) -> bool {
        self.version.starts_with("otty(")
    }

    pub fn display_p3(&self) -> bool {
        cfg!(target_os = "macos") && self.ghostty() && self.ghostty_app
    }

    /// Rex, which answers `XTVERSION` as `rex 0.1.0-preview.20`.
    pub fn rex(&self) -> bool {
        self.version.starts_with("rex ") || rex_by_env()
    }

    pub fn storage_limit(&self) -> usize {
        kitty::storage_limit(self.herdr(), self.rex())
    }

    /// The hand pointer's name. iTerm2 knows only X11 names, and Ghostty has no `hand2`.
    pub fn hand(&self) -> &'static str {
        if self.version.starts_with("iTerm2") { "hand2" } else { "pointer" }
    }
}

impl Tty {
    pub fn open() -> io::Result<Tty> {
        let out = OpenOptions::new().read(true).write(true).open("/dev/tty")?;
        let fd = out.as_raw_fd();
        Ok(Tty { out, saved: None, fd })
    }

    pub fn raw(&mut self) -> io::Result<()> {
        // SAFETY: termios is plain integers, so all zeros is valid; fd is the open tty, and t outlives each call.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(self.fd, &mut t) != 0 {
                return Err(io::Error::last_os_error());
            }
            if self.saved.is_none() {
                self.saved = Some(t);
            }
            libc::cfmakeraw(&mut t);
            t.c_cc[libc::VMIN] = 1;
            t.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(self.fd, libc::TCSANOW, &t) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    pub fn restore(&mut self) {
        if let Some(t) = self.saved {
            // SAFETY: fd is the open tty, and t is the termios tcgetattr filled in.
            unsafe {
                libc::tcsetattr(self.fd, libc::TCSANOW, &t);
                libc::tcflush(self.fd, libc::TCIFLUSH);
            }
        }
    }

    pub fn saved(&self) -> Option<libc::termios> {
        self.saved
    }

    pub fn write(&mut self, bytes: &[u8]) {
        write(&mut self.out, bytes);
    }

    pub fn flush(&mut self) {
        let _ = self.out.flush();
    }

    pub fn size(&self) -> Size {
        size_of(self.fd)
    }

    pub fn read_timeout(&mut self, buf: &mut Vec<u8>, until: Instant, done: impl Fn(&[u8]) -> bool) {
        let mut chunk = [0u8; 4096];
        while !done(buf) {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            if !readable(self.fd, left) {
                continue;
            }
            match self.out.read(&mut chunk) {
                Ok(n) if n > 0 => {
                    crate::trace::READ.fetch_add(n, Ordering::Relaxed);
                    buf.extend_from_slice(&chunk[..n]);
                }
                _ => break,
            }
        }
    }

    /// Asks the terminal what it can do, and waits up to `timeout` for the answer. Returns the bytes that came
    /// after it, which are keys. The shared memory and temp file the graphics queries name live only for the probe.
    pub fn probe(&mut self, timeout: Duration) -> (Probe, Vec<u8>) {
        let (shm_name, temp_path) = (kitty::shm_name(), kitty::temp_path("q"));
        let _ = kitty::shm_write(&shm_name, &[0, 0, 0]);
        let _ = crate::tmp::write_private(std::path::Path::new(&temp_path), &[0, 0, 0]);
        let b64 = |s: &str| kitty::base64(s.as_bytes());
        let q = format!(
            "\x1b[16t\x1b[>0q\x1b[?2026$p\x1b[?1016$p{BACKGROUND_QUERY}\x1b_Gi=4001,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b_Gi=4002,s=1,v=1,a=q,t=s,f=24;{}\x1b\\\x1b_Gi=4003,s=1,v=1,a=q,t=t,f=24;{}\x1b\\\x1b[c",
            b64(&shm_name),
            b64(&temp_path)
        );
        self.write(q.as_bytes());
        self.flush();
        let mut buf = Vec::new();
        self.read_timeout(&mut buf, Instant::now() + timeout, |b| find_da1(b).is_some());
        // herdr answers the graphics queries after the DA1 reply. Without this wait, the late replies would
        // read as no graphics, and then as keys.
        if find_da1(&buf).is_some() && graphics_replies(&buf) < 3 {
            self.read_timeout(&mut buf, Instant::now() + GRAPHICS_GRACE, |b| graphics_replies(b) >= 3);
        }
        if find_da1(&buf).is_some() && graphics_replies(&buf) == 0 && String::from_utf8_lossy(&buf).contains("P>|ghostty") {
            let until = Instant::now() + GRAPHICS_RETRY;
            while graphics_replies(&buf) == 0 && Instant::now() < until {
                self.write(b"\x1b_Gi=4001,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\");
                self.flush();
                self.read_timeout(&mut buf, (Instant::now() + GRAPHICS_GRACE).min(until), |b| graphics_replies(b) > 0);
            }
        }
        kitty::shm_unlink(&shm_name);
        let _ = std::fs::remove_file(&temp_path);
        crate::trace::log(format_args!("probe {}", buf.escape_ascii()));
        let (mut p, keys) = parse_probe(&buf);
        p.tmux = std::env::var_os("TMUX").is_some();
        p.ghostty_app = std::env::var_os("GHOSTTY_RESOURCES_DIR").is_some();
        (p, keys)
    }
}

const SCHEME_ON: &str = "\x1b[?2031h\x1b[?996n";
const SCHEME_OFF: &str = "\x1b[?2031l";

fn scheme(params: &str) -> Option<bool> {
    match params {
        "?997;1" => Some(true),
        "?997;2" => Some(false),
        _ => None,
    }
}

pub const BACKGROUND_QUERY: &str = "\x1b]11;?\x1b\\";
const SCHEME_REQUERY: &str = "\x1b[?996n\x1b]11;?\x1b\\";

/// Asks for the scheme again: the background alone once the terminal has answered it.
pub fn scheme_ask(background: bool) -> &'static str {
    if background { BACKGROUND_QUERY } else { SCHEME_REQUERY }
}

fn dark_background(s: &str) -> Option<bool> {
    let rgb = s.split("]11;rgb:").nth(1)?;
    let mut ch = rgb.split(['/', '\x1b', '\x07']).take(3).map(|h| {
        let v = u32::from_str_radix(h, 16).ok()?;
        let max = (1u32 << (4 * h.len().clamp(1, 4))) - 1;
        Some(f64::from(v) / f64::from(max))
    });
    let (r, g, b) = (ch.next()??, ch.next()??, ch.next()??);
    Some(0.2126 * r + 0.7152 * g + 0.0722 * b < 0.5)
}

/// How long to wait for graphics replies that follow the DA1 reply.
const GRAPHICS_GRACE: Duration = Duration::from_millis(150);
const GRAPHICS_RETRY: Duration = Duration::from_secs(1);

fn graphics_replies(b: &[u8]) -> usize {
    let s = String::from_utf8_lossy(b);
    ["Gi=4001;", "Gi=4002;", "Gi=4003;"].iter().filter(|k| s.contains(*k)).count()
}

/// Where the probe's replies end: after DA1, or after the last graphics reply when that comes later.
fn probe_end(buf: &[u8]) -> Option<usize> {
    let da1 = find_da1(buf)?;
    let s = String::from_utf8_lossy(buf);
    let last = s.rfind("Gi=400").and_then(|i| s[i..].find("\x1b\\").map(|j| i + j + 2));
    Some(last.map_or(da1, |l| l.max(da1)).min(buf.len()))
}

fn cell_reply(params: &str) -> Option<(u16, u16)> {
    let nums: Vec<u16> = params.strip_prefix("6;")?.split(';').filter_map(|n| n.parse().ok()).collect();
    match nums[..] {
        [h, w] => Some((w, h)),
        _ => None,
    }
}

fn parse_probe(buf: &[u8]) -> (Probe, Vec<u8>) {
    let mut p = Probe::default();
    let s = String::from_utf8_lossy(buf).into_owned();
    if let Some(i) = s.find("[6;") {
        p.cell = cell_reply(s[i + 1..].split('t').next().unwrap_or(""));
    }
    if let Some(i) = s.find("P>|") {
        p.version = s[i + 3..].split('\x1b').next().unwrap_or("").to_string();
    }
    p.sync = s.contains("[?2026;1$y") || s.contains("[?2026;2$y");
    p.pixel_mouse = ["1", "2", "3"].iter().any(|v| s.contains(&format!("[?1016;{v}$y")));
    p.kitty_direct = s.contains("Gi=4001;OK");
    p.kitty_shm = s.contains("Gi=4002;OK");
    p.kitty_temp = s.contains("Gi=4003;OK");
    let background = dark_background(&s);
    p.background = background.is_some();
    p.dark = background.or_else(|| s.find("[?997;").and_then(|i| s.get(i + 1..i + 7)).and_then(scheme));
    let end = probe_end(buf);
    p.answered = end.is_some();
    let rest = end.map_or_else(Vec::new, |end| buf[end..].to_vec());
    (p, rest)
}

/// Mode 1003 reports every move, so hover works with no button held.
pub const MOUSE_ON: &str = "\x1b[?1003h\x1b[?1006h";
pub const PIXEL_MOUSE_ON: &str = "\x1b[?1016h";
/// Also puts the pointer shape back (OSC 22), which hover may have changed.
pub const MOUSE_OFF: &str = "\x1b[?1003l\x1b[?1006l\x1b[?1016l\x1b]22;\x1b\\";
/// Kitty keyboard flag 1, so Cmd-C reaches the viewer as `CSI 99;9u`.
/// Pop it before leaving the alternate screen: each screen keeps its own stack.
pub const KEYS_ON: &str = "\x1b[>1u";
pub const KEYS_OFF: &str = "\x1b[<1u";

/// The tests wait for `WROTE` bytes, so every byte must go through here.
pub fn write(out: &mut File, bytes: &[u8]) {
    let _held = WRITE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let _ = out.write_all(bytes);
    crate::trace::WROTE.fetch_add(bytes.len(), Ordering::Relaxed);
}

/// Asks the terminal for a pointer shape (OSC 22). Terminals without OSC 22 ignore it.
pub fn pointer(shape: &str) -> String {
    format!("\x1b]22;{shape}\x1b\\")
}

pub fn size_of(fd: i32) -> Size {
    let mut ws = libc::winsize { ws_row: 0, ws_col: 0, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: TIOCGWINSZ writes one winsize through the pointer, and a bad fd only returns an error.
    unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) };
    Size { cols: ws.ws_col, rows: ws.ws_row, xpix: ws.ws_xpixel, ypix: ws.ws_ypixel }
}

/// Clears the screen in the current background color. Not `CSI 2 J`: Rex frees every stored image on it, which kitty
/// does only for images without a placement, so tiles the viewer keeps would have to go again.
pub const CLEAR: &str = "\x1b[H\x1b[J";

/// Starts a synchronized update (mode 2026): the terminal shows nothing it gets until `SYNC_END`.
pub const SYNC_BEGIN: &str = "\x1b[?2026h";
pub const SYNC_END: &str = "\x1b[?2026l";

/// The alternate screen, cleared, with no line wrap and no cursor, and mouse and key reports on. With `title` it
/// saves the window title, which `title` then changes.
pub fn enter(pixel_mouse: bool, title: bool) -> String {
    format!("{}\x1b[?1049h\x1b[?7l\x1b[?25l\x1b[2J\x1b[H{MOUSE_ON}{KEYS_ON}{SCHEME_ON}{}", if title { "\x1b[22;0t" } else { "" }, if pixel_mouse { PIXEL_MOUSE_ON } else { "" })
}

/// Undoes `enter`. Rex keeps no saved titles, so an empty title first gives it back its own.
pub fn leave(title: bool) -> String {
    format!("{MOUSE_OFF}{KEYS_OFF}{SCHEME_OFF}\x1b[0m\x1b[2J\x1b[?25h\x1b[?7h\x1b[?1049l{}", if title { "\x1b]2;\x1b\\\x1b[23;0t" } else { "" })
}

/// Sets the window title, which terminals such as Rex show on the tab.
pub fn title(text: &str) -> String {
    format!("\x1b]2;{}\x1b\\", printable(text))
}

/// `n` spaces at a cell that the terminal opens as `url` (OSC 8), with `id` joining a link's cells across rows.
/// Bytes outside printable ASCII are percent-encoded, so a link in a file can't end the sequence.
pub fn hyperlink(out: &mut String, (row, col): (u16, u16), n: u16, id: usize, url: &str) {
    use std::fmt::Write;
    let _ = write!(out, "\x1b[{row};{col}H\x1b]8;id=mddog-{id};");
    for b in url.bytes() {
        if (0x21..0x7f).contains(&b) {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out.push_str("\x1b\\");
    out.extend(std::iter::repeat_n(' ', usize::from(n)));
    out.push_str("\x1b]8;;\x1b\\");
}

/// `n` plain spaces at a cell, taking back a link `hyperlink` wrote there.
pub fn unlink(out: &mut String, (row, col): (u16, u16), n: u16) {
    use std::fmt::Write;
    let _ = write!(out, "\x1b[{row};{col}H");
    out.extend(std::iter::repeat_n(' ', usize::from(n)));
}

pub fn on_panic_restore(saved: Option<libc::termios>, title: bool) {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Ok(mut f) = OpenOptions::new().write(true).open("/dev/tty") {
            let _ = f.write_all(leave(title).as_bytes());
            let _ = f.flush();
            if let Some(t) = saved {
                // SAFETY: f is open for this call, and t is the termios tcgetattr filled in.
                unsafe { libc::tcsetattr(f.as_raw_fd(), libc::TCSANOW, &t) };
            }
        }
        prev(info);
        std::process::exit(101);
    }));
}

impl Drop for Tty {
    fn drop(&mut self) {
        self.restore();
    }
}

pub fn readable(fd: i32, timeout: Duration) -> bool {
    if fd < 0 || fd as usize >= libc::FD_SETSIZE {
        return true;
    }
    let micros = timeout.as_micros().min(i32::MAX as u128) as i64;
    let mut tv = libc::timeval { tv_sec: micros / 1_000_000, tv_usec: (micros % 1_000_000) as _ };
    // SAFETY: fd_set is plain integers, so all zeros is valid, and fd < FD_SETSIZE (checked above) keeps FD_SET in bounds.
    unsafe {
        let mut set: libc::fd_set = std::mem::zeroed();
        libc::FD_ZERO(&mut set);
        libc::FD_SET(fd, &mut set);
        libc::select(fd + 1, &mut set, std::ptr::null_mut(), std::ptr::null_mut(), &mut tv) > 0
    }
}

pub fn width(s: &str) -> usize {
    let alef = |c: char| matches!(c, '\u{622}' | '\u{623}' | '\u{625}' | '\u{627}');
    let mut from = 0;
    let mut w = 0;
    for (i, _) in s.match_indices(alef) {
        w += UnicodeWidthStr::width(&s[from..i]);
        from = i;
    }
    w + UnicodeWidthStr::width(&s[from..])
}

pub fn fit(s: &str, max: usize) -> (String, usize) {
    let mut out = String::new();
    for c in s.chars() {
        out.push(c);
        if width(&out) > max {
            out.pop();
            break;
        }
    }
    let w = width(&out);
    (out, w)
}

pub fn wrap(text: &str, cols: usize) -> String {
    let cols = if cols < 20 { 80 } else { cols };
    let mut out = String::new();
    for para in text.split('\n') {
        let mut line = String::new();
        for w in para.split(' ') {
            if !line.is_empty() && width(&line) + 1 + width(w) > cols {
                out.push_str(&line);
                out.push('\n');
                line.clear();
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(w);
        }
        out.push_str(&line);
        out.push('\n');
    }
    out.pop();
    out
}

pub fn printable(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { '\u{fffd}' } else { c }).collect()
}

pub fn find_da1(b: &[u8]) -> Option<usize> {
    let mut i = 0;
    while i + 3 < b.len() {
        if b[i] == 0x1b && b[i + 1] == b'[' && b[i + 2] == b'?' {
            let mut j = i + 3;
            while j < b.len() && (b[j].is_ascii_digit() || b[j] == b';') {
                j += 1;
            }
            if j < b.len() && b[j] == b'c' {
                return Some(j + 1);
            }
        }
        i += 1;
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Ctrl(char),
    Enter,
    Esc,
    Backspace,
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
    WheelUp(u16, u16),
    WheelDown(u16, u16),
    WheelLeft(u16, u16),
    WheelRight(u16, u16),
    Mouse(Click, u16, u16),
    /// Cmd-C, sent only by terminals that took the kitty keyboard push.
    Copy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Click {
    Press,
    Drag,
    Release,
    /// The pointer moved with no button held.
    Move,
}

fn cell(params: &str) -> Option<(u16, u16)> {
    let mut it = params[1..].split(';').skip(1).map(|n| n.parse::<i32>().ok().map(|v| v.clamp(1, i32::from(u16::MAX)) as u16));
    Some((it.next()??, it.next()??))
}

fn control(c: u8) -> Key {
    match c {
        b'\r' | b'\n' => Key::Enter,
        0x08 | 0x7f => Key::Backspace,
        _ => Key::Ctrl((b'a' + c - 1) as char),
    }
}

/// Reads a kitty keyboard key, `CSI code ; mods u`. Ctrl-letters become the
/// key their control byte gives, so they act as they do without the protocol.
fn csi_u(params: &str) -> Option<Key> {
    let mut fields = params.split(';').map(|f| f.split(':').next().unwrap_or(""));
    let code: u32 = fields.next()?.parse().ok()?;
    let mods = fields.next().map_or(Some(1), |m| m.parse::<u32>().ok())?.saturating_sub(1) & !(64 | 128);
    match (mods, char::from_u32(code)?) {
        (8, 'c') => Some(Key::Copy),
        (4 | 5, c @ 'a'..='z') => Some(control(c as u8 - b'a' + 1)),
        (0, '\x1b') | (4 | 5, '[') => Some(Key::Esc),
        // Kitty sends these as legacy bytes, but a terminal may not.
        (0, c @ ('\r' | '\t' | '\x7f')) => Some(control(c as u8)),
        // The keypad's own keys, which flag 1 also reports in this form.
        _ => match code {
            57399..=57415 => Some(match b"0123456789./*-+\r="[(code - 57399) as usize] {
                b'\r' => Key::Enter,
                c => Key::Char(c.into()),
            }),
            57417 => Some(Key::Left),
            57418 => Some(Key::Right),
            57419 => Some(Key::Up),
            57420 => Some(Key::Down),
            57421 => Some(Key::PageUp),
            57422 => Some(Key::PageDown),
            57423 => Some(Key::Home),
            57424 => Some(Key::End),
            _ => None,
        },
    }
}

/// The longest unfinished graphics reply the input keeps while it waits for the rest. A reply to a placement is
/// under 150 bytes.
const MAX_REPLY: usize = 256;

/// Whether `rest`, what follows `ESC _`, can be the start of a graphics reply: `Gi=` and the image's id.
fn reply_start(rest: &[u8]) -> bool {
    let n = rest.len().min(3);
    rest[..n] == b"Gi="[..n] && rest.get(3).is_none_or(u8::is_ascii_digit)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    Key(Key),
    /// The terminal no longer holds this image: it answered a placement with `ENOENT`.
    Gone(u32),
    Scheme(bool),
    Background(bool),
    Cell((u16, u16)),
}

pub fn parse_keys(buf: &mut Vec<u8>, flush_esc: bool) -> Vec<Key> {
    parse_input(buf, flush_esc)
        .into_iter()
        .filter_map(|i| match i {
            Input::Key(k) => Some(k),
            Input::Gone(_) | Input::Scheme(_) | Input::Background(_) | Input::Cell(_) => None,
        })
        .collect()
}

/// Reads keys and the replies the viewer acts on from `buf`, and drops other replies. Leaves an unfinished
/// sequence in `buf` unless `flush_esc` is set.
pub fn parse_input(buf: &mut Vec<u8>, flush_esc: bool) -> Vec<Input> {
    let mut keys = Vec::new();
    let mut i = 0;
    let b = &buf[..];
    while i < b.len() {
        let c = b[i];
        if c == 0x1b {
            if i + 1 >= b.len() {
                if flush_esc {
                    keys.push(Input::Key(Key::Esc));
                    i += 1;
                }
                break;
            }
            let n = b[i + 1];
            if n == b'[' || n == b'O' {
                let mut j = i + 2;
                while j < b.len() && !(0x40..=0x7e).contains(&b[j]) {
                    j += 1;
                }
                if j >= b.len() {
                    if flush_esc {
                        i = b.len();
                    }
                    break;
                }
                let params = std::str::from_utf8(&b[i + 2..j]).unwrap_or("");
                match (b[j], params) {
                    (b'A', _) => keys.push(Input::Key(Key::Up)),
                    (b'B', _) => keys.push(Input::Key(Key::Down)),
                    (b'C', _) => keys.push(Input::Key(Key::Right)),
                    (b'D', _) => keys.push(Input::Key(Key::Left)),
                    (b'H', _) => keys.push(Input::Key(Key::Home)),
                    (b'F', _) => keys.push(Input::Key(Key::End)),
                    (b'~', "5") => keys.push(Input::Key(Key::PageUp)),
                    (b'~', "6") => keys.push(Input::Key(Key::PageDown)),
                    (b'~', "1" | "7") => keys.push(Input::Key(Key::Home)),
                    (b'~', "4" | "8") => keys.push(Input::Key(Key::End)),
                    (b'u', p) => keys.extend(csi_u(p).map(Input::Key)),
                    (b'n', p) => keys.extend(scheme(p).map(Input::Scheme)),
                    (b't', p) => keys.extend(cell_reply(p).map(Input::Cell)),
                    (b'M' | b'm', p) if p.starts_with('<') => {
                        let code: u32 = p[1..].split(';').next().and_then(|x| x.parse().ok()).unwrap_or(0);
                        let side = |(c, r)| if code & 1 == 0 { Key::WheelLeft(c, r) } else { Key::WheelRight(c, r) };
                        if b[j] == b'M' {
                            match code & !0x1c {
                                64 | 65 if code & 4 != 0 => keys.extend(cell(p).map(side).map(Input::Key)),
                                66 | 67 => keys.extend(cell(p).map(side).map(Input::Key)),
                                64 => keys.extend(cell(p).map(|(c, r)| Key::WheelUp(c, r)).map(Input::Key)),
                                65 => keys.extend(cell(p).map(|(c, r)| Key::WheelDown(c, r)).map(Input::Key)),
                                0 => keys.extend(cell(p).map(|(c, r)| Key::Mouse(Click::Press, c, r)).map(Input::Key)),
                                32 => keys.extend(cell(p).map(|(c, r)| Key::Mouse(Click::Drag, c, r)).map(Input::Key)),
                                35 => keys.extend(cell(p).map(|(c, r)| Key::Mouse(Click::Move, c, r)).map(Input::Key)),
                                _ => {}
                            }
                        } else if code & !0x1c == 0 {
                            keys.extend(cell(p).map(|(c, r)| Key::Mouse(Click::Release, c, r)).map(Input::Key));
                        }
                    }
                    _ => {}
                }
                i = j + 1;
                continue;
            }
            if matches!(n, b']' | b'P' | b'_' | b'^' | b'X') {
                // A reply holds no ESC but its ST, so another ESC means Alt+P or the like began it:
                // drop the two bytes and read on, or every mouse report after it would wait.
                let end = (i + 2..b.len()).find(|&j| b[j] == 0x07 || b[j] == 0x1b).map(|j| (j, b.get(j + 1)));
                if n == b']'
                    && let Some((j, after)) = end
                    && (b[j] == 0x07 || after == Some(&b'\\'))
                    && let Some(dark) = std::str::from_utf8(&b[i + 1..j]).ok().and_then(dark_background)
                {
                    keys.push(Input::Background(dark));
                }
                match end {
                    Some((j, _)) if b[j] == 0x07 => i = j + 1,
                    Some((j, Some(b'\\'))) => {
                        if n == b'_'
                            && let Some(id) = std::str::from_utf8(&b[i + 2..j]).ok().and_then(kitty::gone)
                        {
                            keys.push(Input::Gone(id));
                        }
                        i = j + 2;
                    }
                    Some((j, Some(_))) => i = j,
                    // A graphics reply cut between reads waits for its end, or its tail would read as keys.
                    Some(_) | None if n == b'_' && reply_start(&b[i + 2..]) && b.len() - i <= MAX_REPLY => break,
                    // Alt+_ and the like: drop the two bytes and read the keys after them.
                    Some(_) | None if flush_esc && n == b'_' && b.len() - i <= MAX_REPLY => i += 2,
                    Some(_) | None if flush_esc => i = b.len(),
                    Some(_) | None => break,
                }
                continue;
            }
            keys.push(Input::Key(Key::Esc));
            i += 1;
            continue;
        }
        match c {
            0x01..=0x1a | 0x7f => keys.push(Input::Key(control(c))),
            _ => {
                let len = match c {
                    0xc0..=0xdf => 2,
                    0xe0..=0xef => 3,
                    0xf0..=0xf7 => 4,
                    _ => 1,
                };
                let tail = &b[i + 1..b.len().min(i + len)];
                if !tail.iter().all(|&t| (0x80..=0xbf).contains(&t)) {
                    i += 1;
                    continue;
                }
                if i + len > b.len() {
                    if flush_esc {
                        i = b.len();
                    }
                    break;
                }
                match std::str::from_utf8(&b[i..i + len]) {
                    Ok(s) => {
                        keys.extend(s.chars().map(Key::Char).map(Input::Key));
                        i += len;
                    }
                    Err(_) => i += 1,
                }
                continue;
            }
        }
        i += 1;
    }
    buf.drain(..i.min(buf.len()));
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hyperlink_wraps_spaces_and_encodes_what_could_end_it() {
        let mut out = String::new();
        hyperlink(&mut out, (3, 5), 2, 7, "https://x.test/a b\x1b\\\u{7}é");
        assert_eq!(out, "\x1b[3;5H\x1b]8;id=mddog-7;https://x.test/a%20b%1B\\%07%C3%A9\x1b\\  \x1b]8;;\x1b\\");
        let mut out = String::new();
        unlink(&mut out, (3, 5), 2);
        assert_eq!(out, "\x1b[3;5H  ");
    }

    #[test]
    fn cell_size_comes_from_the_window_then_the_probe_then_a_default() {
        // iTerm2 on a Retina screen: the window in device pixels, the probe's answer in points.
        let size = Size { cols: 80, rows: 24, xpix: 1600, ypix: 960 };
        let probe = Probe { cell: Some((10, 20)), ..Probe::default() };
        assert_eq!(probe.cell_px(size, 2.0), (20, 40));
        assert_eq!(probe.cell_px(Size { xpix: 0, ypix: 0, ..size }, 2.0), (10, 20));
        assert_eq!(Probe::default().cell_px(Size { xpix: 0, ..size }, 2.0), (16, 32));
        assert_eq!(Size { cols: 0, ..size }.cell_px(2.0), None);
    }

    #[test]
    fn a_small_font_is_not_taken_as_points_when_the_terminal_answered_the_probe() {
        // Ghostty zoomed far out, here or under herdr: 12 px cells. Doubled, the tiles went over herdr's image quota.
        let size = Size { cols: 215, rows: 78, xpix: 2580, ypix: 1872 };
        let probe = Probe { cell: Some((19, 38)), ..Probe::default() };
        assert_eq!(probe.cell_px(size, 2.0), (12, 24));
        // Warp ignores `CSI 16 t` and gives its window in points.
        let warp = Size { cols: 89, rows: 53, xpix: 749, ypix: 863 };
        assert_eq!(Probe::default().cell_px(warp, 2.0), (16, 32));
    }

    #[test]
    fn a_window_size_in_points_is_scaled_to_pixels() {
        let warp = Size { cols: 89, rows: 53, xpix: 749, ypix: 863 };
        assert_eq!(warp.cell_px(2.0), Some((16, 32)));
        assert_eq!(warp.cell_px(1.0), Some((8, 16)));
        let px = Size { cols: 80, rows: 24, xpix: 1600, ypix: 960 };
        assert_eq!(px.cell_px(2.0), Some((20, 40)));
    }

    #[test]
    fn medium_prefers_shared_memory() {
        let p = |kitty_shm, kitty_temp| Probe { kitty_shm, kitty_temp, kitty_direct: true, ..Probe::default() }.medium();
        assert_eq!((p(true, true), p(false, true), p(false, false)), (kitty::Medium::Shm, kitty::Medium::Temp, kitty::Medium::Direct));
        let tmux = Probe { kitty_direct: true, tmux: true, ..Probe::default() };
        assert_eq!(tmux.medium(), kitty::Medium::Zlib, "tmux decodes PNG only when built with libpng, but zlib always");
    }

    #[test]
    fn only_the_ghostty_app_shows_image_pixels_as_display_p3() {
        let libghostty = Probe { version: "ghostty 1.3.2-dev".into(), ..Probe::default() };
        assert!(!libghostty.display_p3());
        assert_eq!(Probe { ghostty_app: true, ..libghostty }.display_p3(), cfg!(target_os = "macos"));
    }

    #[test]
    fn refuses_by_the_environment() {
        let env_with = |vars: &'static [(&str, &str)], images: bool| refused_by_env(|k| vars.iter().find(|v| v.0 == k).map(|v| v.1.into()), || images);
        let env = |vars| env_with(vars, false);
        let tmux = &[("TMUX", "/tmp/tmux-1/default,1,0"), ("TERM_PROGRAM", "tmux")];
        assert_eq!(env(tmux), Some(Refused::Tmux));
        assert_eq!(env_with(tmux, true), None);
        assert_eq!(env(&[("ZELLIJ", "0")]), Some(Refused::Zellij));
        assert_eq!(env(&[("TERM_PROGRAM", "WarpTerminal")]), Some(Refused::Warp));
        assert_eq!(env(&[("TERM_PROGRAM", "otty")]), Some(Refused::Otty));
        assert_eq!(env(&[("TERM_PROGRAM", "ghostty")]), None);
    }

    #[test]
    fn tmux_shows_images_only_when_built_with_them_and_the_terminal_has_kitty_graphics() {
        let now = 1_000_000;
        assert_eq!(tmux_report("1 999990 256,clipboard,kittygraphics,sync\n", now), TmuxImages::Yes);
        assert_eq!(tmux_report("0 999990 256,clipboard,kittygraphics,sync\n", now), TmuxImages::No);
        assert_eq!(tmux_report(" 999990 256,clipboard,kittygraphics,sync\n", now), TmuxImages::No);
        assert_eq!(tmux_report("", now), TmuxImages::No);
        assert_eq!(tmux_report("1 999999 256,clipboard,sixel,sync\n", now), TmuxImages::NotYet);
        assert_eq!(tmux_report("1 999995 \n", now), TmuxImages::NotYet);
        assert_eq!(tmux_report("1 999994 256,clipboard,sixel,sync\n", now), TmuxImages::No);
        assert_eq!(tmux_report("1  256,clipboard,sixel,sync\n", now), TmuxImages::No);
    }

    #[test]
    fn wraps_at_spaces() {
        assert_eq!(wrap("aaaa bbbb cccc dddd eeee ffff", 20), "aaaa bbbb cccc dddd\neeee ffff");
        assert_eq!(wrap("short", 80), "short");
    }

    #[test]
    fn entering_asks_for_scheme_reports_and_the_scheme() {
        assert!(enter(false, true).contains("\x1b[?2031h\x1b[?996n"), "a return from the editor would miss a scheme change");
        assert!(leave(true).contains("\x1b[?2031l"));
    }

    #[test]
    fn a_requery_skips_the_scheme_report_once_the_background_answered() {
        assert_eq!(scheme_ask(true), BACKGROUND_QUERY);
        assert_eq!(scheme_ask(false), SCHEME_REQUERY);
        assert_eq!(SCHEME_REQUERY, format!("\x1b[?996n{BACKGROUND_QUERY}"));
    }

    #[test]
    fn a_cell_size_report_is_no_key() {
        let mut b = b"\x1b[6;44;20tj\x1b[4;1320;1860t".to_vec();
        assert_eq!(parse_input(&mut b, true), vec![Input::Cell((20, 44)), Input::Key(Key::Char('j'))]);
    }

    #[test]
    fn a_scheme_report_is_no_key() {
        let mut b = b"\x1b[?997;1nj\x1b[?997;2n".to_vec();
        assert_eq!(parse_input(&mut b, true), vec![Input::Scheme(true), Input::Key(Key::Char('j')), Input::Scheme(false)]);
        let mut b = b"\x1b]11;rgb:ffff/ffff/ffff\x1b\\k\x1b]11;rgb:0d/11/17\x07".to_vec();
        assert_eq!(parse_input(&mut b, true), vec![Input::Background(false), Input::Key(Key::Char('k')), Input::Background(true)]);
    }

    #[test]
    fn the_probe_reads_the_terminal_scheme() {
        let dark_bg = b"\x1b]11;rgb:0a0a/0a0a/0f0f\x1b\\\x1b[?62;22c";
        assert_eq!(parse_probe(dark_bg).0.dark, Some(true));
        let light_bg = b"\x1b]11;rgb:ffff/fefe/f0f0\x07\x1b[?62;22c";
        assert_eq!(parse_probe(light_bg).0.dark, Some(false));
        let both = b"\x1b[?997;2n\x1b]11;rgb:2828/2c2c/3434\x1b\\\x1b[?62;22c";
        assert_eq!(parse_probe(both).0.dark, Some(true), "the background wins: Ghostty reports the desktop's scheme, not its own colors");
        assert_eq!(parse_probe(b"\x1b[?997;1n\x1b[?62;22c").0.dark, Some(true), "with no background, the scheme report decides");
        assert_eq!(parse_probe(b"\x1b[?62;22c").0.dark, None);
    }

    #[test]
    fn parses_keys() {
        let mut b = b"jk\x1b[A\x1b[6~\x04/\x1b[<65;3;4M\r\x7f".to_vec();
        let keys = parse_keys(&mut b, true);
        assert_eq!(keys, vec![Key::Char('j'), Key::Char('k'), Key::Up, Key::PageDown, Key::Ctrl('d'), Key::Char('/'), Key::WheelDown(3, 4), Key::Enter, Key::Backspace]);
        assert!(b.is_empty());
    }

    #[test]
    fn parses_left_button_sgr() {
        let mut b = b"\x1b[<0;12;5M\x1b[<32;13;5M\x1b[<0;14;6m\x1b[<2;1;1M\x1b[<2;1;1m\x1b[<35;1;1M\x1b[<0;;1M\x1b[<39;7;8M\x1b[<34;2;2M".to_vec();
        let keys = parse_keys(&mut b, true);
        assert_eq!(keys, vec![Key::Mouse(Click::Press, 12, 5), Key::Mouse(Click::Drag, 13, 5), Key::Mouse(Click::Release, 14, 6), Key::Mouse(Click::Move, 1, 1), Key::Mouse(Click::Move, 7, 8)]);
        assert!(b.is_empty());
    }

    #[test]
    fn parses_side_wheel() {
        let mut b = b"\x1b[<68;7;3M\x1b[<69;8;4M\x1b[<66;9;5M\x1b[<67;10;6M\x1b[<71;1;2M\x1b[<64;1;1M".to_vec();
        let keys = parse_keys(&mut b, true);
        assert_eq!(keys, vec![Key::WheelLeft(7, 3), Key::WheelRight(8, 4), Key::WheelLeft(9, 5), Key::WheelRight(10, 6), Key::WheelRight(1, 2), Key::WheelUp(1, 1)]);
    }

    #[test]
    fn readable_waits_for_input() {
        let (r, mut w) = io::pipe().unwrap();
        assert!(!readable(r.as_raw_fd(), Duration::from_millis(10)));
        w.write_all(b"x").unwrap();
        assert!(readable(r.as_raw_fd(), Duration::from_millis(10)));
        assert!(readable(libc::FD_SETSIZE as i32 + 10, Duration::ZERO));
    }

    #[test]
    fn kitty_gives_its_version() {
        let kitty = |v: &str| Probe { version: v.into(), ..Probe::default() }.kitty();
        assert_eq!(["kitty(0.48.2)", "kitty(1.0)", "kitty(x)", "ghostty 1.3", ""].map(kitty), [Some((0, 48)), Some((1, 0)), Some((0, 0)), None, None]);
    }

    #[test]
    fn printable_replaces_control_characters() {
        assert_eq!(printable("a\x1b]52;c;eA==\x07b\u{9b}2J\u{7f}é"), "a\u{fffd}]52;c;eA==\u{fffd}b\u{fffd}2J\u{fffd}é");
    }

    #[test]
    fn lam_and_alef_take_a_cell_each() {
        assert_eq!(["سلام", "الأول", "والآخر", "لا لا", "لَا", "👨\u{200d}💻", "ab"].map(width), [4, 5, 6, 5, 2, 2, 2]);
        assert_eq!(fit("سلام دنیا", 5), ("سلام ".into(), 5));
    }

    #[test]
    fn fit_counts_terminal_cells() {
        assert_eq!(width("笔记.md"), 7);
        assert_eq!(fit("笔记.md", 3), ("笔".to_string(), 2));
        assert_eq!(fit("ab🚀c", 4), ("ab🚀".to_string(), 4));
        assert_eq!(fit("plain", 10), ("plain".to_string(), 5));
    }

    #[test]
    fn lone_escape_waits_unless_flushed() {
        let mut b = b"\x1b".to_vec();
        assert!(parse_keys(&mut b, false).is_empty());
        assert_eq!(parse_keys(&mut b, true), vec![Key::Esc]);
    }

    #[test]
    fn probe_reads_graphics_replies_that_follow_the_da1_reply() {
        // herdr answers DA1 first, then the graphics queries. Those replies are not keys.
        let (p, rest) = parse_probe(b"\x1b[?62;22c\x1b_Gi=4001;OK\x1b\\\x1b_Gi=4002;EINVAL\x1b\\\x1b_Gi=4003;EINVAL\x1b\\j");
        assert!(p.kitty_direct && !p.no_graphics());
        assert_eq!(rest, b"j");
        assert_eq!(graphics_replies(b"\x1b_Gi=4001;OK\x1b\\\x1b_Gi=4003;OK\x1b\\"), 2);
    }

    #[test]
    fn probe_flags_missing_graphics_only_after_an_answer() {
        let (p, rest) = parse_probe(b"\x1b_Gi=4001;OK\x1b\\\x1b_Gi=4002;EBADF\x1b\\\x1b[?62;22cj");
        assert!(p.kitty_direct && !p.no_graphics());
        assert_eq!(rest, b"j");
        let (p, _) = parse_probe(b"\x1b[?62;22c");
        assert!(p.no_graphics());
        let (p, _) = parse_probe(b"");
        assert!(!p.no_graphics());
    }

    #[test]
    fn probe_reads_pixel_mouse_support() {
        assert!(parse_probe(b"\x1b[?1016;2$y\x1b[?62;22c").0.pixel_mouse);
        assert!(!parse_probe(b"\x1b[?1016;0$y\x1b[?62;22c").0.pixel_mouse);
        assert!(!parse_probe(b"\x1b[?62;22c").0.pixel_mouse);
    }

    #[test]
    fn pixel_reports_in_the_padding_clamp_to_the_edge() {
        let mut b = b"\x1b[<0;-3;250M\x1b[<0;1200;-1m".to_vec();
        assert_eq!(parse_keys(&mut b, true), vec![Key::Mouse(Click::Press, 1, 250), Key::Mouse(Click::Release, 1200, 1)]);
    }

    #[test]
    fn drops_terminal_replies() {
        let mut b = b"\x1bP>|libghostty 1.3\x1b\\j".to_vec();
        assert_eq!(parse_keys(&mut b, true), vec![Key::Char('j')]);
        let mut b = b"\x1b]11;rgb:0a0a/0b0b/0f0f\x07k".to_vec();
        assert_eq!(parse_keys(&mut b, true), vec![Key::Char('k')]);
        let mut b = b"\x1b_Gi=4001;OK\x1b\\".to_vec();
        assert!(parse_keys(&mut b, true).is_empty());
        assert!(b.is_empty());
    }

    #[test]
    fn a_missing_image_reply_reaches_the_viewer() {
        let mut b = b"\x1b_Gi=26,p=1;ENOENT: image not found\x1b\\j\x1b_Gi=4001;OK\x1b\\".to_vec();
        assert_eq!(parse_input(&mut b, true), vec![Input::Gone(26), Input::Key(Key::Char('j'))]);
        assert!(b.is_empty());
    }

    #[test]
    fn a_graphics_reply_split_across_reads_still_arrives() {
        for cut in [2, 3, 15] {
            let reply = b"\x1b_Gi=26,p=1;ENOENT: image not found\x1b\\j";
            let mut b = reply[..cut].to_vec();
            assert!(parse_input(&mut b, true).is_empty(), "cut at {cut}");
            b.extend_from_slice(&reply[cut..]);
            assert_eq!(parse_input(&mut b, true), vec![Input::Gone(26), Input::Key(Key::Char('j'))], "cut at {cut}");
        }
    }

    #[test]
    fn alt_underscore_does_not_hold_the_keys_after_it() {
        // Alone, it may be a reply cut after its first two bytes.
        let mut b = b"\x1b_".to_vec();
        assert!(parse_input(&mut b, true).is_empty());
        b.extend_from_slice(b"j");
        assert_eq!(parse_input(&mut b, true), vec![Input::Key(Key::Char('j'))]);
        let mut b = b"\x1b_Gj".to_vec();
        assert_eq!(parse_input(&mut b, true), vec![Input::Key(Key::Char('G')), Input::Key(Key::Char('j'))]);
    }

    #[test]
    fn alt_p_does_not_hold_the_input_after_it() {
        let mut b = b"\x1bP\x1b[<35;5;6Mj".to_vec();
        assert_eq!(parse_keys(&mut b, false), vec![Key::Mouse(Click::Move, 5, 6), Key::Char('j')]);
        assert!(b.is_empty());
    }

    #[test]
    fn partial_reply_waits_then_drops() {
        let mut b = b"\x1b]11;rgb:0a".to_vec();
        assert!(parse_keys(&mut b, false).is_empty());
        assert_eq!(b.len(), 11);
        assert!(parse_keys(&mut b, true).is_empty());
        assert!(b.is_empty());
    }

    #[test]
    fn bad_utf8_keeps_next_key() {
        let mut b = b"\xc3j".to_vec();
        assert_eq!(parse_keys(&mut b, true), vec![Key::Char('j')]);
        let mut b = b"\xe2j".to_vec();
        assert_eq!(parse_keys(&mut b, true), vec![Key::Char('j')]);
        let mut b = b"\xe2\x82".to_vec();
        assert!(parse_keys(&mut b, false).is_empty());
        assert_eq!(b.len(), 2);
        assert!(parse_keys(&mut b, true).is_empty());
        assert!(b.is_empty());
        let mut b = "é€".as_bytes().to_vec();
        assert_eq!(parse_keys(&mut b, false), vec![Key::Char('é'), Key::Char('€')]);
    }

    #[test]
    fn probe_finds_otty_by_its_version() {
        assert!(parse_probe(b"\x1bP>|otty(1.6.5)\x1b\\\x1b[?62;4;22c").0.otty());
        assert!(!parse_probe(b"\x1bP>|ghostty 1.2.0\x1b\\\x1b[?62;22c").0.otty());
    }

    #[test]
    fn probe_reads_cell_size_and_version() {
        let (p, _) = parse_probe(b"\x1b[6;38;19t\x1bP>|libghostty 1.3\x1b\\\x1b[?62;22c");
        assert_eq!(p.cell, Some((19, 38)));
        assert_eq!(p.version, "libghostty 1.3");
        assert_eq!(p.hand(), "pointer");
        assert!(!p.ghostty(), "herdr's libghostty doesn't say which terminal shows its images");
        // Ghostty 1.3.2's own answer.
        let (p, _) = parse_probe(b"\x1bP>|ghostty 1.3.2-main-+22391ed64\x1b\\\x1b[?62;22;52c");
        assert!(p.ghostty());
        let (p, _) = parse_probe(b"\x1b[6;38t\x1b[?62;22c");
        assert_eq!(p.cell, None);
        assert_eq!(p.version, "");
        let (p, _) = parse_probe(b"\x1bP>|iTerm2 3.6.6\x1b\\\x1b[?62;22c");
        assert_eq!(p.hand(), "hand2");
        assert!(p.iterm2());
        let (p, _) = parse_probe(b"\x1b[6;34;17t\x1bP>|rex 0.1.0-preview.20\x1b\\\x1b[?62;22c");
        assert!(p.rex() && !p.ghostty());
    }

    #[test]
    fn probe_finds_rex_and_its_image_quota() {
        // Rex 0.1.0-preview.20's own answer.
        let (p, _) = parse_probe(b"\x1bP>|rex 0.1.0-preview.20\x1b\\\x1b[?62;22c");
        assert!(p.rex() && !p.herdr());
        assert!(p.storage_limit() + kitty::TILE_BYTES <= 128 << 20, "tiles past Rex's 128 MiB quota are dropped");
    }

    #[test]
    fn rex_placeholder_size_is_unknown_only_under_rex() {
        let placeholder = Size { cols: 80, rows: 24, xpix: 640, ypix: 384 };
        assert!(placeholder.unknown(true) && !placeholder.unknown(false));
        assert!(Size { cols: 80, rows: 24, xpix: 0, ypix: 0 }.unknown(false));
        assert!(!Size { cols: 100, rows: 40, xpix: 1800, ypix: 1520 }.unknown(true));
        let forced = Size { cols: 140, rows: 40, xpix: 1120, ypix: 640 };
        assert!(!forced.unknown(true) && forced.stand_in(true) && !forced.stand_in(false));
    }

    #[test]
    fn parses_ss3_and_tilde_keys() {
        let mut b = b"\x1bOA\x1bOB\x1bOC\x1bOD\x1b[1~\x1b[7~\x1b[4~\x1b[8~\x1b[H\x1b[F\x1b[5~".to_vec();
        assert_eq!(parse_keys(&mut b, true), vec![Key::Up, Key::Down, Key::Right, Key::Left, Key::Home, Key::Home, Key::End, Key::End, Key::Home, Key::End, Key::PageUp]);
        assert!(b.is_empty());
    }

    #[test]
    fn kitty_keys_parse_like_legacy_bytes() {
        let cases: &[(&[u8], &[Key])] = &[
            (b"\x1b[99;9u", &[Key::Copy]),
            (b"\x1b[99;73u\x1b[99;137u", &[Key::Copy, Key::Copy]),
            (b"\x1b[99;5u", &[Key::Ctrl('c')]),
            (b"\x1b[99;6u", &[Key::Ctrl('c')]),
            (b"\x1b[100;5u\x1b[117;5u\x1b[122;5u", &[Key::Ctrl('d'), Key::Ctrl('u'), Key::Ctrl('z')]),
            (b"\x1b[105;5u\x1b[104;5u\x1b[109;5u", &[Key::Ctrl('i'), Key::Backspace, Key::Enter]),
            (b"\x1b[100;69u", &[Key::Ctrl('d')]),
            (b"\x1b[27u\x1b[27;1u\x1b[27;65u", &[Key::Esc, Key::Esc, Key::Esc]),
            (b"\x1b[99;5:1u", &[Key::Ctrl('c')]),
            (b"\x1b[99:67;5u", &[Key::Ctrl('c')]),
            (b"\x1b[91;5u", &[Key::Esc]),
            (b"\x1b[13u\x1b[9u\x1b[127u", &[Key::Enter, Key::Ctrl('i'), Key::Backspace]),
            (b"\x1b[57399u\x1b[57408u\x1b[57409u\x1b[57413u\x1b[57415u", &[Key::Char('0'), Key::Char('9'), Key::Char('.'), Key::Char('+'), Key::Char('=')]),
            (b"\x1b[57414u\x1b[57419u\x1b[57420;2u\x1b[57421u\x1b[57424u", &[Key::Enter, Key::Up, Key::Down, Key::PageUp, Key::End]),
        ];
        for (input, want) in cases {
            let mut b = input.to_vec();
            assert_eq!(parse_keys(&mut b, true), *want, "{}", printable(&String::from_utf8_lossy(input)));
            assert!(b.is_empty());
        }
    }

    #[test]
    fn unknown_kitty_keys_drop_whole() {
        let mut b = b"\x1b[106;3uj\x1b[99;13uk\x1b[57441;2u\x1b[?1u\x1b[;5u\x1b[1114112;5u\x1b[99;3u".to_vec();
        assert_eq!(parse_keys(&mut b, true), vec![Key::Char('j'), Key::Char('k')]);
    }

    #[test]
    fn split_kitty_key_waits() {
        let mut b = b"j\x1b[99;".to_vec();
        assert_eq!(parse_keys(&mut b, false), vec![Key::Char('j')]);
        b.extend_from_slice(b"9u");
        assert_eq!(parse_keys(&mut b, false), vec![Key::Copy]);
    }

    #[test]
    fn tab_is_ctrl_i() {
        let mut b = b"a\tb".to_vec();
        assert_eq!(parse_keys(&mut b, true), vec![Key::Char('a'), Key::Ctrl('i'), Key::Char('b')]);
    }

    #[test]
    fn incomplete_csi_waits_unless_flushed() {
        let mut b = b"j\x1b[1".to_vec();
        assert_eq!(parse_keys(&mut b, false), vec![Key::Char('j')]);
        assert_eq!(b, b"\x1b[1");
        assert!(parse_keys(&mut b, true).is_empty());
        assert!(b.is_empty());
        let mut b = b"\x1bO".to_vec();
        assert!(parse_keys(&mut b, false).is_empty());
        assert_eq!(b, b"\x1bO");
        assert!(parse_keys(&mut b, true).is_empty());
        assert!(b.is_empty());
    }
}
