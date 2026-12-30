use std::fs::File;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::term::{self, Size};
use crate::theme::{self, Rgb, Theme};
use crate::{appearance, trace};

const STEP: Duration = Duration::from_millis(100);
/// A page ready sooner shows without a skeleton. Warm starts are ready in about 40 to 75 ms.
const DELAY: Duration = Duration::from_millis(100);
const _: () = assert!(DELAY.as_millis() <= 100, "a longer blank screen is noticed");
/// Once drawn, the skeleton stays at least this long, so it never flashes.
const MIN_SHOWN: Duration = Duration::from_millis(100);
const SWEEP: usize = 14;
const FONTS_NOTE_AFTER: Duration = Duration::from_millis(500);
const FONTS_NOTE: &str = "Reading fonts. The first run is slower.";

/// The colors and margins of a skeleton, taken from the page it stands in for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Look {
    pub dark: bool,
    pub bg: Rgb,
    /// The theme's `--mddog-skeleton` minus its `--mddog-bg`.
    pub lift: [f64; 3],
    pub bar_bg: Rgb,
    pub muted: Rgb,
    pub pad_cols: u16,
    pub pad_rows: u16,
    pub max_cols: u16,
}

impl Look {
    /// `cell` is the cell size in device pixels.
    pub fn new(t: &Theme, scale: f64, cell: (u32, u32)) -> Look {
        let bg = t.palette.bg;
        let (s, b) = (theme::channels(t.palette.skeleton), theme::channels(bg));
        let pad = |px: u32| (f64::from(crate::render::layout::PAD) * scale / f64::from(px.max(1))).round() as u16;
        Look {
            dark: t.dark,
            bg,
            lift: std::array::from_fn(|i| f64::from(s[i]) - f64::from(b[i])),
            bar_bg: t.palette.bar_bg,
            muted: t.palette.fg_muted,
            pad_cols: pad(cell.0),
            pad_rows: pad(cell.1),
            max_cols: crate::config::get().max_width.0,
        }
    }

    fn mix(&self, k: f64) -> Rgb {
        let bg = theme::channels(self.bg);
        theme::pack(std::array::from_fn(|i| (f64::from(bg[i]) + self.lift[i] * k).round().clamp(0.0, 255.0) as u8))
    }

    fn bar(&self) -> Rgb {
        self.mix(1.0)
    }

    /// The shimmer: past the bars on a dark page, between the bars and the page on a light one.
    fn shine(&self) -> Rgb {
        self.mix(if self.dark { 2.0 } else { 0.25 })
    }

    fn code(&self) -> Rgb {
        self.mix(if self.dark { 0.35 } else { 0.375 })
    }
}

#[derive(Clone, Copy, Default)]
struct Tune {
    scale: Option<f64>,
    /// The probe's cell, and the terminal size it holds for.
    cell: Option<((u32, u32), Size)>,
}

#[derive(Clone, Copy)]
enum Shown {
    No,
    Writing,
    Since(Instant),
}

struct Shared {
    stop: AtomicBool,
    drawn: Mutex<Shown>,
    tune: Mutex<Tune>,
    shown: Mutex<appearance::Shown>,
}

/// Locks `m` even if the other thread panicked while holding it. The values are plain data, so a
/// poisoned one is still usable.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Draws a skeleton of a page on the terminal until it is dropped, if the page takes longer than
/// `DELAY` to show.
pub struct Loader {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Loader {
    pub fn start(fd: i32, name: &str, shown: appearance::Shown) -> Loader {
        let shared = Arc::new(Shared { stop: AtomicBool::new(false), drawn: Mutex::new(Shown::No), tune: Mutex::new(Tune::default()), shown: Mutex::new(shown) });
        let s = shared.clone();
        let name = term::printable(name);
        let thread = std::thread::spawn(move || {
            let shown = Instant::now() + DELAY;
            while !s.stop.load(Ordering::Acquire) && Instant::now() < shown {
                std::thread::park_timeout(shown.saturating_duration_since(Instant::now()));
            }
            // SAFETY: the viewer keeps the tty fd open while a Loader runs, and only the clone outlives this line.
            let Ok(fd) = unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned() else { return };
            let mut out = File::from(fd);
            let fd = out.as_raw_fd();
            // A terminal it can't draw in yet waits, so the minimum time starts at a visible frame.
            let rex = term::rex_by_env();
            let mut last = None;
            for i in 0.. {
                let size = term::size_of(fd);
                if !drawable(size, rex) {
                    if s.stop.load(Ordering::Acquire) {
                        break;
                    }
                    std::thread::park_timeout(Duration::from_millis(5));
                    continue;
                }
                {
                    // Checked under the lock `finish` takes, so a frame is either never drawn or waited for.
                    let mut drawn = lock(&s.drawn);
                    if s.stop.load(Ordering::Acquire) {
                        break;
                    }
                    if matches!(*drawn, Shown::No) {
                        *drawn = Shown::Writing;
                    }
                }
                let look = {
                    let t = *lock(&s.tune);
                    let scale = t.scale.unwrap_or(crate::term::screen::SCALE_GUESS);
                    let theme = lock(&s.shown).theme();
                    Look::new(theme, scale, cell_for(t, size, scale))
                };
                let note = crate::render::text::reading_fonts_since().filter(|t| t.elapsed() >= FONTS_NOTE_AFTER).map(|_| FONTS_NOTE);
                let bytes = frame(i, &name, note, size, &look, last != Some((size, look, note)));
                term::write(&mut out, bytes.as_bytes());
                if last.is_none() {
                    // The minimum time counts from when the frame is out, not when it was started.
                    *lock(&s.drawn) = Shown::Since(Instant::now());
                    trace::mark("skeleton drawn");
                }
                last = Some((size, look, note));
                std::thread::park_timeout(STEP);
            }
        });
        Loader { shared, thread: Some(thread) }
    }

    /// Gives the skeleton what the terminal probe found: the screen scale, and the cell size in device pixels for
    /// a terminal of `size`.
    pub fn tune(&self, scale: f64, cell: (u32, u32), size: Size, shown: appearance::Shown) {
        *lock(&self.shared.tune) = Tune { scale: Some(scale), cell: Some((cell, size)) };
        *lock(&self.shared.shown) = shown;
    }

    /// Stops the skeleton, after it has been up for `MIN_SHOWN` if it was drawn.
    pub fn finish(self) {
        {
            // Stops under the lock, so the thread either sees the stop or has a frame to wait for.
            let drawn = lock(&self.shared.drawn);
            if matches!(*drawn, Shown::No) {
                self.shared.stop.store(true, Ordering::Release);
                return;
            }
        }
        loop {
            let shown = *lock(&self.shared.drawn);
            let left = match shown {
                Shown::Since(at) => (at + MIN_SHOWN).saturating_duration_since(Instant::now()),
                _ => Duration::from_millis(1),
            };
            if left.is_zero() || self.thread.as_ref().is_none_or(JoinHandle::is_finished) {
                break;
            }
            std::thread::sleep(left);
        }
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            t.thread().unpark();
            let _ = t.join();
        }
        if matches!(*lock(&self.shared.drawn), Shown::Since(_)) {
            trace::mark("skeleton cleared");
        }
    }
}

#[derive(Clone, Copy)]
enum Line {
    Gap,
    /// A heading as wide as this percent of the page.
    Head(u16),
    Text(u16),
    /// A line in a code block; 0 is a padding row.
    Code(u16),
}

use Line::*;

const PAGE: &[Line] = &[Head(42), Gap, Text(100), Text(96), Text(58), Gap, Text(100), Text(88), Text(34), Gap];
const REPEAT: &[Line] = &[Code(0), Code(30), Code(54), Code(46), Code(20), Code(0), Gap, Head(26), Gap, Text(100), Text(97), Text(92), Text(66), Gap, Text(100), Text(48), Gap];

/// Whether the skeleton can draw in a terminal of `size`: not one too small, nor a Rex block at its stand-in size,
/// which Rex shows at the top of the real pane until the real size comes.
fn drawable(size: Size, rex: bool) -> bool {
    size.cols > 0 && size.rows >= 2 && !(rex && size.unknown(true))
}

/// The cell in device pixels for a terminal of `size`: the probe's, else the window's. A size that changed since the
/// probe, such as a Rex block's real size after its stand-in, has new cells.
fn cell_for(t: Tune, size: Size, scale: f64) -> (u32, u32) {
    let probed = t.cell.filter(|&(_, at)| at == size).map(|(c, _)| c);
    probed.or_else(|| size.cell_px(scale)).unwrap_or_else(|| term::fallback_cell(scale))
}

/// Draws frame `i` of the skeleton for a terminal of `size`, with the status row at the bottom.
/// `full` clears the screen first; later frames redraw only the bars.
pub fn frame(i: usize, name: &str, note: Option<&str>, size: Size, look: &Look, full: bool) -> String {
    let cols = usize::from(size.cols);
    if cols == 0 || size.rows < 2 {
        return String::new();
    }
    let sgr = |kind: u8, c: Rgb| if kind == 4 { theme::bg(c) } else { theme::fg(c) };
    let mut out = String::from(term::SYNC_BEGIN);
    if full {
        let status = note.map_or_else(|| format!(" {name} "), |n| format!(" {name}  {n} "));
        let (line, w) = term::fit(&status, cols);
        out.push_str(&format!("\x1b[0m{}{}\x1b[{};1H{}{}{line}{}\x1b[0m", sgr(4, look.bg), term::CLEAR, size.rows, sgr(4, look.bar_bg), sgr(3, look.muted), " ".repeat(cols - w)));
    }
    let page = cols.min(usize::from(look.max_cols));
    let pad = usize::from(look.pad_cols).min(page / 4);
    let left = (cols - page) / 2 + pad;
    let width = page - 2 * pad;
    let span = width + 2 * width / 3;
    let lead = (i % SWEEP) * span / SWEEP;
    let (bar, shine, code) = (look.bar(), look.shine(), look.code());
    let first = usize::from(look.pad_rows).min(usize::from(size.rows) / 4) + 1;
    for (row, line) in (first..usize::from(size.rows)).zip(PAGE.iter().chain(REPEAT.iter().cycle())) {
        let (pct, glyph, ground) = match *line {
            Gap => continue,
            Head(p) => (p, '█', look.bg),
            Text(p) => (p, '▀', look.bg),
            Code(p) => (p, '▀', code),
        };
        let inset = if matches!(line, Code(_)) { 2.min(width / 4) } else { 0 };
        let len = (width - 2 * inset) * usize::from(pct) / 100;
        out.push_str(&format!("\x1b[{row};{}H{}", left + 1, sgr(4, ground)));
        if matches!(line, Code(_)) {
            out.push_str(&" ".repeat(inset));
        }
        let mut level = usize::MAX;
        for x in 0..len {
            let d = (inset + x + row).abs_diff(lead);
            let l = 3usize.saturating_sub(d * 3 / (width / 6).max(1));
            if l != level {
                level = l;
                let k = l as f64 / 3.0;
                let (a, b) = (theme::channels(bar), theme::channels(shine));
                out.push_str(&sgr(3, theme::pack(std::array::from_fn(|i| (f64::from(a[i]) + (f64::from(b[i]) - f64::from(a[i])) * k).round() as u8))));
            }
            out.push(glyph);
        }
        if matches!(line, Code(_)) {
            out.push_str(&" ".repeat(width - inset - len));
        }
    }
    out.push_str("\x1b[0m");
    out.push_str(term::SYNC_END);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: Size = Size { cols: 40, rows: 11, xpix: 0, ypix: 0 };
    fn look(name: &str) -> Look {
        Look::new(theme::builtin(name).unwrap(), 2.0, (16, 32))
    }

    static DARK: std::sync::LazyLock<Look> = std::sync::LazyLock::new(|| Look { pad_rows: 1, ..look("github-dark") });

    #[test]
    fn look_follows_the_theme_and_the_page_padding() {
        let dark = look("github-dark");
        assert_eq!((dark.pad_cols, dark.pad_rows), (3, 2));
        let light = look("github-light");
        assert_eq!(light.bg, 0xffffff);
        assert_eq!(light.bar(), theme::builtin("github-light").unwrap().palette.skeleton);
        assert!(light.bar() < light.bg && light.shine() > light.bar());
        // A darker page keeps the bars as far above it.
        let lower = Look { bg: 0x03070d, ..dark };
        assert_eq!(lower.bar(), dark.bar() - 0x0a0a0a);
    }

    #[test]
    fn a_light_theme_draws_no_dark_cells() {
        let light = theme::builtin("github-light").unwrap().palette;
        let f = frame(3, "a.md", None, Size { rows: 30, ..SIZE }, &look("github-light"), true);
        assert!(f.contains(&theme::bg(light.bar_bg)) && f.contains(&theme::fg(light.fg_muted)));
        for c in crate::viewer::sgr_colors(&f) {
            assert!(theme::channels(c).iter().all(|&v| v > 80) || c == light.fg_muted, "dark color {c:?} in {f:?}");
        }
    }

    #[test]
    fn full_frame_paints_the_page_and_the_status_row() {
        let f = frame(0, "a.md", None, SIZE, &DARK, true);
        assert!(f.starts_with(&format!("\x1b[?2026h\x1b[0m{}\x1b[H\x1b[J\x1b[11;1H", theme::bg(DARK.bg))));
        assert!(f.contains(&format!(" a.md {}", " ".repeat(34))));
        assert!(f.ends_with("\x1b[0m\x1b[?2026l"));
        assert!(!frame(0, "a.md", None, SIZE, &DARK, false).contains("a.md"));
    }

    #[test]
    fn the_status_row_says_why_the_page_is_slow() {
        let f = frame(0, "a.md", Some(FONTS_NOTE), Size { cols: 90, ..SIZE }, &DARK, true);
        assert!(f.contains(&format!(" a.md  {FONTS_NOTE} ")), "{f:?}");
        assert!(!frame(0, "a.md", Some(FONTS_NOTE), SIZE, &DARK, false).contains(FONTS_NOTE));
    }

    #[test]
    fn lays_out_a_heading_text_and_a_code_block_inside_the_padding() {
        let f = frame(SWEEP - 1, "a.md", None, Size { rows: 30, ..SIZE }, &DARK, false);
        // The heading sits below the top padding, 42% of the 34 columns between the margins.
        let bar = format!("{}{}", theme::bg(DARK.bg), theme::fg(DARK.bar()));
        assert!(f.contains(&format!("\x1b[2;4H{bar}{}", "█".repeat(14))));
        assert!(f.contains(&format!("\x1b[4;4H{bar}{}", "▀".repeat(34))));
        // Row 3 is a gap, and the code block starts on row 12 with a padding row.
        assert!(!f.contains("\x1b[3;4H"));
        let code = format!("\x1b[12;4H{}  {}", theme::bg(DARK.code()), " ".repeat(32));
        assert!(f.contains(&code), "{f:?}");
        assert!(!f.contains("\x1b[30;"));
    }

    #[test]
    fn a_wide_terminal_centers_the_skeleton_at_the_max_width() {
        let wide = Look { max_cols: 100, ..*DARK };
        let f = frame(SWEEP - 1, "a.md", None, Size { cols: 200, rows: 30, ..SIZE }, &wide, false);
        let bar = format!("{}{}", theme::bg(DARK.bg), theme::fg(DARK.bar()));
        assert!(f.contains(&format!("\x1b[4;54H{bar}{}", "▀".repeat(94))), "{f:?}");
        assert!(!f.contains("\x1b[4;4H"));
    }

    #[test]
    fn the_shimmer_moves() {
        let a = frame(0, "a.md", None, SIZE, &DARK, false);
        let b = frame(3, "a.md", None, SIZE, &DARK, false);
        assert_ne!(a, b);
        assert_eq!(a, frame(SWEEP, "a.md", None, SIZE, &DARK, false));
        assert!(b.contains(&theme::fg(DARK.shine())));
    }

    #[test]
    fn waits_for_a_rex_block_s_real_size() {
        let stand_in = Size { cols: 80, rows: 24, xpix: 640, ypix: 384 };
        assert!(!drawable(stand_in, true) && drawable(stand_in, false));
        assert!(!drawable(Size { cols: 80, rows: 24, xpix: 0, ypix: 0 }, true));
        assert!(drawable(Size { cols: 58, rows: 42, xpix: 1102, ypix: 1596 }, true));
    }

    #[test]
    fn a_new_size_gets_its_own_cells() {
        let stand_in = Size { cols: 80, rows: 24, xpix: 640, ypix: 384 };
        let real = Size { cols: 58, rows: 42, xpix: 1102, ypix: 1596 };
        let t = Tune { scale: Some(2.0), cell: Some(((8, 16), stand_in)) };
        assert_eq!(cell_for(t, stand_in, 2.0), (8, 16));
        assert_eq!(cell_for(t, real, 2.0), (19, 38), "the skeleton kept the stand-in cells");
    }

    #[test]
    fn tiny_terminal_draws_nothing() {
        assert_eq!(frame(0, "a.md", None, Size { cols: 0, rows: 0, xpix: 0, ypix: 0 }, &DARK, true), "");
        assert_eq!(frame(0, "a.md", None, Size { cols: 40, rows: 1, xpix: 0, ypix: 0 }, &DARK, true), "");
        assert!(frame(0, "a.md", None, Size { cols: 2, rows: 3, xpix: 0, ypix: 0 }, &DARK, true).contains(" a"));
    }
}
