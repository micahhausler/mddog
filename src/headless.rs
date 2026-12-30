use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::BuildHasher;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use crate::render::engine::Snapshot;
use crate::render_once::{Page, read};
use crate::term;
use crate::term::kitty;
use crate::watch;

const PROTOCOL: u32 = 2;
const TILE_ROWS: u32 = 100;
/// The desktop pane's cell in CSS px. register.tsx draws a column as `MDD_COLUMN_PX`, so the two change together.
const PANE_CELL: (f64, f64) = (8.0, 16.0);
/// Rows per WebP tile: 160 CSS px at the 16 px row, a fine step for the desktop pane's window of tiles, so
/// little of its 262,144 characters goes to tiles mostly out of view.
const WEBP_ROWS: u32 = 10;
/// The most bytes a WebP tile may take: its 128,000 base64 characters plus the `Svg` markup stay under the
/// desktop's 131,072.
const WEBP_MAX_BYTES: usize = 96_000;
const SVG_MARKUP: usize = 1024;
const _: () = assert!(WEBP_MAX_BYTES.div_ceil(3) * 4 + SVG_MARKUP <= 131_072, "the desktop refuses the tile");
/// The most bytes a small copy should take, so seven fill no more than 190,000 of a drawing's characters.
const WEBP_SMALL_MAX: usize = 20_000;
/// A tile under this is text: no lossy copy can save enough to matter.
const WEBP_LOSSY_FROM: usize = 12_000;

enum Event {
    /// The file or the config changed.
    Changed,
    Want(Vec<u32>),
    Drawn(u64, u64, Result<OutTile, String>),
    Closed,
}

pub fn run(file: PathBuf, cols: u16, webp: bool) -> i32 {
    let desktop = std::thread::spawn(crate::appearance::desktop_dark);
    std::thread::spawn(crate::render::svg::warm);
    let dir = crate::tmp::tiles_dir();
    if let Err(e) = std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700).create(&dir) {
        eprintln!("mdd: can't make {}: {}", dir.display(), crate::error::io(&e));
        return 1;
    }
    if let Ok(mut signals) = signal_hook::iterator::Signals::new([libc::SIGTERM, libc::SIGINT, libc::SIGHUP]) {
        let dir = dir.clone();
        std::thread::spawn(move || {
            if signals.forever().next().is_some() {
                let _ = std::fs::remove_dir_all(&dir);
                std::process::exit(0);
            }
        });
    }
    let (tx, rx) = mpsc::channel();
    let reload = Arc::new(AtomicBool::new(false));
    if let Ok(mut signals) = signal_hook::iterator::Signals::new([libc::SIGUSR1]) {
        let (tx, reload) = (tx.clone(), reload.clone());
        std::thread::spawn(move || {
            for _ in signals.forever() {
                reload.store(true, Ordering::SeqCst);
                if tx.send(Event::Changed).is_err() {
                    break;
                }
            }
        });
    }
    let changed = tx.clone();
    let Some(_watcher) = watch::spawn(&file, move || {
        let _ = changed.send(Event::Changed);
    }) else {
        let _ = std::fs::remove_dir_all(&dir);
        eprintln!("mdd: can't watch {} for changes", term::printable(&file.display().to_string()));
        return 1;
    };
    let asks = tx.clone();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            match serde_json::from_str::<Ask>(&line) {
                Ok(a) => {
                    let _ = asks.send(Event::Want(a.want));
                }
                Err(e) => eprintln!("mdd: can't read the request: {e}"),
            }
        }
        let _ = asks.send(Event::Closed);
    });
    // The desktop pane, which asks for WebP, lays the page out at its own cell, whatever terminal Claude Code was
    // started from.
    let page = match Page::open(desktop.join().ok().flatten(), webp.then_some(PANE_CELL)) {
        Ok(p) => p,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dir);
            eprintln!("mdd: {e}");
            return 1;
        }
    };
    let workers = std::thread::available_parallelism().map_or(4, usize::from);
    let mut r = Renderer {
        page,
        file,
        dir,
        cols: u32::from(cols),
        webp,
        tx,
        reload,
        workers,
        round: 0,
        rows: 0,
        stamp: None,
        want: Vec::new(),
        queue: VecDeque::new(),
        asked: HashSet::new(),
        busy: 0,
        held: None,
        kept: HashMap::new(),
        pixels: RandomState::new(),
        shown: HashSet::new(),
        open: true,
    };
    r.refresh();
    // Claude Code SIGKILLs this process on each width change, so the sweep is what removes the old tile folders.
    crate::sweep::spawn();
    while r.open {
        let next = if r.busy < r.workers && !r.queue.is_empty() { rx.try_recv().ok() } else { rx.recv().ok() };
        match next {
            Some(Event::Changed) => {
                while let Ok(e) = rx.recv_timeout(Duration::from_millis(50)) {
                    r.take(e);
                }
                if r.open {
                    r.refresh();
                }
            }
            Some(e) => r.take(e),
            None => r.draw_next(),
        }
    }
    let _ = std::fs::remove_dir_all(&r.dir);
    0
}

struct Renderer {
    page: Page,
    file: PathBuf,
    dir: PathBuf,
    cols: u32,
    /// WebP tiles sized for the desktop app's `Svg` element, instead of PNG tiles for a terminal. Text tiles are
    /// lossless; pictures and small copies can be lossy (see `webp_tile`).
    webp: bool,
    tx: mpsc::Sender<Event>,
    reload: Arc<AtomicBool>,
    /// The most tiles that encode at once.
    workers: usize,
    round: u64,
    rows: u32,
    stamp: Option<Vec<u8>>,
    /// The client's last request: tiles by number, the most urgent first.
    want: Vec<u32>,
    queue: VecDeque<u32>,
    /// The tiles of this round that were drawn or are being drawn.
    asked: HashSet<u32>,
    busy: usize,
    /// After a change, the tiles that wait for the rest of `want`, so the client swaps pages without a blank.
    held: Option<Vec<OutTile>>,
    kept: HashMap<u64, OutTile>,
    /// Keyed at random, so no file can be made whose edited tile hashes like the old one.
    pixels: RandomState,
    shown: HashSet<PathBuf>,
    open: bool,
}

impl Renderer {
    /// The client may still read the files of the page before.
    fn drop_unused(&mut self, before: &HashSet<PathBuf>) {
        let used = |f: &Path| self.shown.contains(f) || before.contains(f);
        self.kept.retain(|_, t| used(&t.picture.file));
        for e in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            if !used(&e.path()) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }

    fn tile_rows(&self) -> u32 {
        if self.webp { WEBP_ROWS } else { TILE_ROWS.min(kitty::tile_rows(self.cols * self.page.cell.0, self.page.cell.1)).max(1) }
    }

    fn refresh(&mut self) {
        if self.reload.swap(false, Ordering::SeqCst) {
            match crate::config::reload() {
                Ok(c) => {
                    self.page.shown.adopt(c.themes);
                    self.stamp = None;
                }
                Err(e) => eprintln!("mdd: config: {e}"),
            }
        }
        let last = self.stamp.take();
        let bytes = match read(&self.file) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("mdd: {e}");
                crate::trace::mark("unreadable");
                return;
            }
        };
        crate::trace::mark("read");
        if last.as_ref() != Some(&bytes) {
            self.rows = self.page.lay_out(&bytes, &self.file, self.cols, &self.page.shown);
            self.round += 1;
            self.asked.clear();
            self.held = Some(Vec::new());
            self.enqueue();
            self.release();
        }
        self.stamp = Some(bytes);
    }

    fn enqueue(&mut self) {
        let count = self.rows.div_ceil(self.tile_rows());
        self.queue = self.want.iter().copied().filter(|i| *i < count && !self.asked.contains(i)).collect();
    }

    fn take(&mut self, e: Event) {
        match e {
            Event::Changed => {}
            Event::Closed => self.open = false,
            Event::Want(want) => {
                self.want = want;
                self.enqueue();
                self.release();
            }
            Event::Drawn(round, key, tile) => {
                self.busy -= 1;
                let tile = tile.map(|t| self.kept.entry(key).or_insert(t).clone());
                if round == self.round {
                    match (tile, &mut self.held) {
                        (Ok(t), Some(held)) => held.push(t),
                        (Ok(t), None) => self.print(vec![t]),
                        (Err(e), _) => eprintln!("mdd: {e}"),
                    }
                }
                self.release();
            }
        }
    }

    fn release(&mut self) {
        if self.queue.is_empty()
            && self.busy == 0
            && let Some(tiles) = self.held.take()
        {
            let before = std::mem::take(&mut self.shown);
            self.print(tiles);
            self.drop_unused(&before);
        }
    }

    fn draw_next(&mut self) {
        let Some(i) = self.queue.pop_front() else { return };
        self.asked.insert(i);
        self.busy += 1;
        let (round, step) = (self.round, self.tile_rows());
        let (top, n) = (i * step, step.min(self.rows - i * step));
        let sharp = self.page.draw(top, n, self.page.scale);
        let key = sharp.as_ref().map_or(0, |bmp| self.pixels.hash_one((i, bmp.width, &bmp.rgba)));
        if let Some(t) = self.kept.get(&key) {
            // The system may have emptied the temp folder since.
            if t.files().all(Path::exists) {
                return self.take(Event::Drawn(round, key, Ok(t.clone())));
            }
            self.kept.remove(&key);
        }
        let shots = sharp.and_then(|bmp| {
            let low = self.webp.then(|| self.page.draw(top, n, fallback_scale(self.page.scale))).transpose()?;
            Ok((bmp, low))
        });
        let (tx, dir) = (self.tx.clone(), self.dir.clone());
        // Encoding takes as long as a snapshot or longer, so it runs on other threads while the next is taken.
        std::thread::spawn(move || {
            let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| shots.and_then(|(bmp, low)| encode(&dir, round, i, &bmp, low.as_ref()))));
            let _ = tx.send(Event::Drawn(round, key, done.unwrap_or_else(|_| Err("can't encode a tile".into()))));
        });
    }

    fn print(&mut self, tiles: Vec<OutTile>) {
        self.shown.extend(tiles.iter().flat_map(OutTile::files).map(Path::to_path_buf));
        let (w, h) = self.page.cell;
        let keep = kitty::storage_limit(term::herdr_by_env(), term::rex_by_env()) / kitty::TILE_BYTES;
        let line = Out { protocol: PROTOCOL, keep, page: self.round, rows: self.rows, tile_rows: self.tile_rows(), width: self.cols * w, row_height: h, tiles };
        let mut out = std::io::stdout().lock();
        if writeln!(out, "{}", serde_json::to_string(&line).unwrap_or_default()).and_then(|()| out.flush()).is_err() {
            self.open = false;
        }
    }
}

/// One line of standard input: the tiles to draw, by number, the most urgent first. It replaces the request before
/// it, so tiles the client scrolled past are never drawn.
#[derive(serde::Deserialize)]
struct Ask {
    want: Vec<u32>,
}

/// One line of standard output: the page, with the tiles drawn since the last line. The plugin's `register.tsx`
/// reads it, so the two change together.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Out {
    protocol: u32,
    /// How many tiles the terminal keeps at once.
    keep: usize,
    /// Goes up when the page changed, and the tiles of the page before are out of date.
    page: u64,
    rows: u32,
    tile_rows: u32,
    /// In pixels of a full-size tile, like `row_height`.
    width: u32,
    row_height: u32,
    tiles: Vec<OutTile>,
}

#[derive(Clone, serde::Serialize)]
struct OutTile {
    tile: u32,
    #[serde(flatten)]
    picture: Picture,
    /// A copy at 1x, for the desktop app to draw where sharp tiles don't fit. WebP only.
    #[serde(skip_serializing_if = "Option::is_none")]
    small: Option<Picture>,
}

impl OutTile {
    fn files(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(&self.picture).chain(&self.small).map(|p| p.file.as_path())
    }
}

#[derive(Clone, serde::Serialize)]
struct Picture {
    file: PathBuf,
    /// WebP only.
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    size: Option<Size>,
}

#[derive(Clone, serde::Serialize)]
struct Size {
    width: usize,
    height: usize,
    bytes: usize,
}

fn encode(dir: &Path, round: u64, i: u32, bmp: &Tile, low: Option<&Tile>) -> Result<OutTile, String> {
    let save = |name: String, bytes: &[u8]| {
        let file = dir.join(name);
        std::fs::write(&file, bytes).map_err(|e| format!("can't write {}: {}", file.display(), crate::error::io(&e)))?;
        Ok::<_, String>(file)
    };
    let Some(low) = low else {
        let png = kitty::png(bmp.width, bmp.height, &bmp.rgba).ok_or("can't encode PNG")?;
        return Ok(OutTile { tile: i, picture: Picture { file: save(format!("{round}-{i}.png"), &png)?, size: None }, small: None });
    };
    let (sharp, small) = webp_tile(bmp, low)?;
    let picture = |name: String, p: Webp| Ok::<_, String>(Picture { file: save(name, &p.bytes)?, size: Some(Size { width: p.width, height: p.height, bytes: p.bytes.len() }) });
    Ok(OutTile { tile: i, picture: picture(format!("{round}-{i}.webp"), sharp)?, small: Some(picture(format!("{round}-{i}s.webp"), small)?) })
}

#[derive(Clone)]
struct Webp {
    bytes: Vec<u8>,
    width: usize,
    height: usize,
}

fn fallback_scale(scale: f64) -> f64 {
    (scale / 2.0).max(1.0).min(scale)
}

/// Encodes a tile and its small copy.
fn webp_tile(bmp: &Tile, low: &Tile) -> Result<(Webp, Webp), String> {
    // Lossless suits text and lossy suits pictures, at a third to a tenth of the other's bytes.
    let lossless = webp(low, None)?;
    let mut small = webp(low, Some(75.0))?;
    if small.bytes.len() > lossless.bytes.len() {
        small = lossless;
    }
    // The plugin must fit the view in small copies, about seven tiles to a drawing.
    if small.bytes.len() > WEBP_SMALL_MAX {
        small = webp(low, Some(40.0))?;
    }
    let mut sharp = webp(bmp, None)?;
    // A picture takes a third of its lossless bytes as lossy, text four fifths or more: only a picture
    // goes lossy, so a pane full of one stays 2x within the desktop's 262,144 characters.
    if sharp.bytes.len() > WEBP_LOSSY_FROM {
        let lossy = webp(bmp, Some(75.0))?;
        if lossy.bytes.len() * 10 <= sharp.bytes.len() * 6 {
            sharp = lossy;
        }
    }
    if sharp.bytes.len() > WEBP_MAX_BYTES {
        sharp = webp(bmp, Some(40.0))?;
    }
    // One `Svg` can't hold it at any useful quality.
    if sharp.bytes.len() > WEBP_MAX_BYTES {
        sharp = small.clone();
    }
    Ok((sharp, small))
}

type Tile = Snapshot<Vec<u8>>;

/// WebP at libwebp's method 2: lossy at `quality` when given, else lossless. Lossless takes about a sixth of
/// a PNG's bytes for a page of text, so a tile fits in the 128 KiB `Svg` source the Claude Code desktop
/// app draws; lossy is for pictures, and for the small copies it draws where sharp tiles don't fit.
fn webp(t: &Tile, quality: Option<f32>) -> Result<Webp, String> {
    let mut cfg = webp::WebPConfig::new().map_err(|()| "can't set up the WebP encoder".to_string())?;
    cfg.lossless = i32::from(quality.is_none());
    // Lossless reads it as effort.
    cfg.quality = quality.unwrap_or(75.0);
    cfg.method = 2;
    let mem = webp::Encoder::from_rgba(&t.rgba[..], t.width as u32, t.height as u32).encode_advanced(&cfg).map_err(|e| format!("can't encode WebP: {e:?}"))?;
    Ok(Webp { bytes: mem.to_vec(), width: t.width, height: t.height })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fallback_tile_is_never_sharper_than_the_page() {
        assert_eq!(fallback_scale(2.0), 1.0);
        assert_eq!(fallback_scale(3.0), 1.5);
        assert_eq!(fallback_scale(1.0), 1.0);
        assert_eq!(fallback_scale(0.75), 0.75);
    }

    fn bitmap(width: usize, height: usize, px: impl Fn(usize, usize) -> [u8; 4]) -> Tile {
        let mut rgba = vec![0; width * height * 4];
        for (i, p) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            p.copy_from_slice(&px(i % width, i / width));
        }
        Snapshot { width, height, rgba }
    }

    /// A fixed xorshift, so the noise and its encoded size are the same on every run.
    fn noise(seed: usize) -> u8 {
        let mut x = (seed as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x >> 32) as u8
    }

    #[test]
    fn flat_tiles_stay_lossless_and_keep_the_small_size() {
        let (bmp, low) = (bitmap(800, 200, |_, _| [250, 250, 250, 255]), bitmap(400, 100, |_, _| [250, 250, 250, 255]));
        let (sharp, small) = webp_tile(&bmp, &low).unwrap();
        assert_eq!(sharp.bytes, webp(&bmp, None).unwrap().bytes);
        assert!(sharp.bytes.len() < WEBP_LOSSY_FROM);
        assert_eq!((sharp.width, sharp.height, small.width, small.height), (800, 200, 400, 100));
    }

    #[test]
    fn pictures_go_lossy() {
        let px = |x: usize, y: usize| [(x / 4) as u8, (y + x / 8) as u8, 128u8.wrapping_add(noise(x * 7 + y * 13) % 24), 255];
        let (bmp, low) = (bitmap(600, 200, px), bitmap(300, 100, px));
        let lossless = webp(&bmp, None).unwrap().bytes;
        assert!(lossless.len() > WEBP_LOSSY_FROM, "the fixture must be big enough to try lossy");
        let sharp = webp_tile(&bmp, &low).unwrap().0.bytes;
        assert!(sharp.len() * 10 <= lossless.len() * 6, "{} lossy against {} lossless", sharp.len(), lossless.len());
    }

    #[test]
    fn a_tile_never_outgrows_one_svg() {
        // The widest tile, 255 columns, full of film grain.
        let px = |x: usize, y: usize| [noise(x + y * 4080) % 128, noise(x + y * 4080 + 1) % 128, noise(x + y * 4080 + 2) % 128, 255];
        let (sharp, small) = webp_tile(&bitmap(4080, 320, px), &bitmap(2040, 160, px)).unwrap();
        assert_eq!((sharp.width, sharp.height), (2040, 160), "{} bytes", sharp.bytes.len());
        assert!(sharp.bytes.len() <= WEBP_MAX_BYTES && small.bytes.len() <= WEBP_MAX_BYTES);
    }
}
