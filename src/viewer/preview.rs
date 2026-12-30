//! The file list's preview: the selected file, scrolled by the wheel or keys, drawn on a worker thread with its own
//! `Engine`.
//! It never uses the network, so browsing a cloned repo tells no image server which files went by.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use super::Event;
use super::picker::Area;
use super::position::{self, Anchor};
use crate::render::engine::{Block, Engine, Frame};
use crate::term::kitty::{self, Medium, Place, Shm};
use crate::theme::Theme;

const KEEP: usize = 6;
/// Screens drawn at once, so the wheel moves through drawn rows between draws.
const SCREENS: u32 = 3;
/// A screen of text takes about one source line per 7 CSS px of height.
const MIN_LINES: usize = 40;
const PX_PER_LINE: f64 = 7.0;
/// Far more than a screen needs, so a huge file costs at most this.
const READ_CAP: usize = 256 << 10;
/// A move this soon after the last is part of a run, such as a held key, and waits until the selection rests this
/// long. macOS repeats a held key every 30 to 120 ms.
pub const REST: Duration = Duration::from_millis(120);

/// What a preview shows: the file as it was, at one size, in one theme.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Key {
    pub path: PathBuf,
    pub mtime: SystemTime,
    /// Device pixels.
    pub width: u32,
    pub max_width: u32,
    pub height: u32,
    pub cell_h: u32,
    /// By address: each theme is read once per run.
    pub theme: usize,
    pub config: usize,
    /// Device pixels drawn, from `top`. The top screen is `0` and `height`.
    pub top: u32,
    pub span: u32,
}

impl Key {
    /// The same file at the same size and theme, whatever part of it is drawn.
    pub fn same_file(&self, o: &Key) -> bool {
        (&self.path, self.mtime, self.width, self.max_width, self.height, self.cell_h, self.theme, self.config) == (&o.path, o.mtime, o.width, o.max_width, o.height, o.cell_h, o.theme, o.config)
    }
}

struct Job {
    key: Key,
    /// A newer round drops the job before it starts.
    round: u64,
    scale: f64,
    theme: &'static Theme,
    smooth: bool,
    display_p3: bool,
}

/// None when the file can't be drawn.
struct Done {
    key: Key,
    scale: f64,
    drawn: Option<Drawn>,
}

/// Tiles top to bottom from `from`, each a whole number of cells tall, with the layout's blocks in CSS px.
struct Drawn {
    from: u32,
    /// Where the file ends, once it is drawn whole.
    end: Option<u32>,
    blocks: Vec<Block>,
    tiles: Tiles,
}

#[derive(Default)]
struct Queue {
    jobs: Vec<Job>,
    /// The worker's job, its round, and whether it is drawing. A job still waiting in an older round gets dropped,
    /// so a new request for it must queue it again.
    busy: Option<(Key, u64, bool)>,
    /// Goes up each time the selection moves to another file, or to another part of the same file.
    round: u64,
    rest_until: Option<Instant>,
    closed: bool,
}

struct Shared {
    q: Mutex<Queue>,
    cv: Condvar,
}

struct Entry {
    key: Key,
    /// Image id and height of each tile. Empty for a file that failed, so it isn't asked for again.
    tiles: Vec<(u32, u32)>,
    bytes: usize,
    /// Device pixels: where the tiles start, how tall they are together, and where the file ends.
    from: u32,
    drawn: u32,
    end: Option<u32>,
    /// The scale it was drawn at, and its layout's blocks in CSS px.
    scale: f64,
    blocks: Vec<Block>,
}

impl Entry {
    /// A file that failed, so it isn't asked for again.
    const fn failed(key: Key) -> Entry {
        Entry { key, tiles: vec![], bytes: 0, from: 0, drawn: 0, end: None, scale: 0.0, blocks: vec![] }
    }
}

/// The text at the top of the selected file's preview, kept across a new size or theme until it is drawn again.
struct Kept {
    path: PathBuf,
    mtime: SystemTime,
    at: Anchor,
    rows: u32,
}

pub struct Preview {
    shared: Arc<Shared>,
    rx: Receiver<Done>,
    /// Oldest first.
    held: Vec<Entry>,
    placed: Vec<u32>,
    medium: Medium,
    limit: usize,
    next_id: u32,
    seq: u64,
    wanted: Option<Key>,
    moved: Option<Instant>,
    /// Stays placed until the selected file's preview is ready, as in fzf.
    shown: Option<Key>,
    /// Device px down the shown file of the screen on show, and whether it is the selected file's own screen.
    top: u32,
    own: bool,
    kept: Option<Kept>,
    /// Dropped once by the terminal. A second drop means it can't hold them.
    dropped: Vec<Key>,
    /// Neighbors that didn't fit beside the selection, not asked for again until it moves.
    unfit: Vec<Key>,
    ahead: bool,
}

impl Drop for Preview {
    fn drop(&mut self) {
        self.shared.q.lock().unwrap_or_else(std::sync::PoisonError::into_inner).closed = true;
        self.shared.cv.notify_all();
    }
}

/// The lines that fill `height` CSS px, plus the link definitions, so links keep their look. None for a short file.
pub fn head(src: &str, height: f64) -> Option<String> {
    let lines = ((height / PX_PER_LINE) as usize).max(MIN_LINES);
    let mut it = src.lines();
    let mut out: String = it.by_ref().take(lines).flat_map(|l| [l, "\n"]).collect();
    let rest: Vec<&str> = it.collect();
    if rest.is_empty() {
        return None;
    }
    out.push('\n');
    for l in rest {
        let t = l.trim_start();
        if l.len() - t.len() <= 3 && t.starts_with('[') && t.contains("]:") {
            out.push_str(l);
            out.push('\n');
        }
    }
    Some(out)
}

/// At most `READ_CAP` bytes. A char the cap splits is dropped, not shown as �.
fn read_start(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut buf = Vec::new();
    std::fs::File::open(path).ok()?.take(READ_CAP as u64).read_to_end(&mut buf).ok()?;
    if buf.len() == READ_CAP
        && let Err(e) = std::str::from_utf8(&buf)
        && e.error_len().is_none()
    {
        buf.truncate(e.valid_up_to());
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

/// Each tile's height and pixels.
type Tiles = Vec<(u32, Shm)>;

fn draw(engine: &mut Option<Engine>, job: &Job) -> Option<Drawn> {
    let k = &job.key;
    let css_w = f64::from(k.width) / job.scale;
    let need = f64::from(k.top + k.span) / job.scale;
    let css_max = f64::from(k.max_width) / job.scale;
    let e = engine.get_or_insert_with(|| {
        let e = Engine::new(css_w, job.scale, job.smooth);
        e.set_offline(true);
        e.set_still(true);
        e
    });
    e.set_display_p3(job.display_p3);
    let frame = Frame { width: css_w, max_width: css_max, scale: job.scale, gutter: crate::config::get().line_numbers, ..e.frame() };
    let src = read_start(&k.path)?;
    let base = crate::render::images::base_dir(&k.path, false);
    let callouts = crate::config::get().callouts;
    let whole = match head(&src, need) {
        Some(cut) => {
            e.load(&cut, &base, frame, job.theme, callouts);
            // Tall blocks can push the cut's end above the bottom of the preview.
            let short = e.layout().height < need;
            if short {
                e.load(&src, &base, frame, job.theme, callouts);
            }
            short
        }
        None => {
            e.load(&src, &base, frame, job.theme, callouts);
            true
        }
    };
    let ch = k.cell_h.max(1);
    let layout = e.layout();
    let end = whole.then(|| ((layout.height * job.scale).ceil() as u32).div_ceil(ch) * ch);
    let to = end.map_or(k.top + k.span, |end| (k.top + k.span).min(end.max(k.height)));
    let from = to.saturating_sub(k.span).min(k.top);
    let step = kitty::tile_rows(k.width, k.cell_h).max(1) * k.cell_h;
    let mut tiles = vec![];
    let mut top = from;
    while top < to {
        let h = step.min(to - top);
        let s = e.snapshot(f64::from(top) / job.scale, f64::from(h) / job.scale, job.scale, |n| Shm::create(kitty::shm_name(), n))?;
        tiles.push((s.height as u32, s.rgba));
        top += h;
    }
    Some(Drawn { from, end, blocks: layout.blocks, tiles })
}

/// The parts of tiles stacked from `from` that show in the screen `top..top + h`, as (id, offset on screen, offset in
/// tile, rows), in device px.
fn crop(tiles: &[(u32, u32)], from: u32, top: u32, h: u32) -> Vec<(u32, u32, u32, u32)> {
    let mut at = from;
    let mut parts = vec![];
    for &(id, th) in tiles {
        let (a, b) = (at.max(top), (at + th).min(top + h));
        if a < b {
            parts.push((id, a - top, a - at, b - a));
        }
        at += th;
    }
    parts
}

/// Waits out the rest, then marks the job as drawing. False when the selection moved on.
fn rested(shared: &Shared, round: u64) -> bool {
    let mut q = shared.q.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    loop {
        if q.closed || q.round != round {
            return false;
        }
        let left = q.rest_until.map_or(Duration::ZERO, |t| t.saturating_duration_since(Instant::now()));
        if left.is_zero() {
            // Under the same lock, so no request can queue the job again from here on.
            if let Some(b) = &mut q.busy {
                b.2 = true;
            }
            return true;
        }
        q = shared.cv.wait_timeout(q, left).unwrap_or_else(std::sync::PoisonError::into_inner).0;
    }
}

fn work(shared: &Shared, tx: &Sender<Done>, wake: &Sender<Event>) {
    let mut engine = None;
    loop {
        let job = {
            let mut q = shared.q.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                if q.closed {
                    return;
                }
                if !q.jobs.is_empty() {
                    let job = q.jobs.remove(0);
                    q.busy = Some((job.key.clone(), job.round, false));
                    break job;
                }
                q = shared.cv.wait(q).unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };
        if !rested(shared, job.round) {
            crate::trace::log(format_args!("preview dropped file={}", job.key.path.display()));
            shared.q.lock().unwrap_or_else(std::sync::PoisonError::into_inner).busy = None;
            continue;
        }
        crate::trace::mark("preview start");
        let drawn = draw(&mut engine, &job);
        crate::trace::mark("preview drawn");
        // Under one lock, so an idle worker means its previews have been sent.
        let mut q = shared.q.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        q.busy = None;
        if tx.send(Done { key: job.key, scale: job.scale, drawn }).is_err() || wake.send(Event::Previewed).is_err() {
            return;
        }
    }
}

impl Preview {
    /// `first_id` keeps the image ids apart from the page's. `ahead` also draws the selection's neighbors, which a
    /// terminal slow with images (iTerm2) can't afford.
    pub fn new(wake: Sender<Event>, medium: Medium, limit: usize, first_id: u32, ahead: bool) -> Preview {
        let shared = Arc::new(Shared { q: Mutex::default(), cv: Condvar::new() });
        let (tx, rx) = mpsc::channel();
        let s = shared.clone();
        let _ = std::thread::Builder::new().name("preview".into()).stack_size(crate::render::STACK).spawn(move || work(&s, &tx, &wake));
        Preview {
            shared,
            rx,
            held: vec![],
            placed: vec![],
            medium,
            limit,
            next_id: first_id,
            seq: 1 << 40,
            wanted: None,
            moved: None,
            shown: None,
            top: 0,
            own: false,
            kept: None,
            dropped: vec![],
            unfit: vec![],
            ahead,
        }
    }

    pub fn owns(&self, id: u32) -> bool {
        self.held.iter().any(|e| e.tiles.iter().any(|&(t, _)| t == id))
    }

    pub fn shown(&self) -> Option<&Key> {
        self.shown.as_ref()
    }

    pub fn failed(&self, key: &Key) -> bool {
        self.held.iter().any(|e| &e.key == key && e.tiles.is_empty())
    }

    pub fn wanted(&self) -> Option<&Key> {
        self.wanted.as_ref()
    }

    pub fn pending(&self) -> bool {
        let q = self.shared.q.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        !q.jobs.is_empty() || q.busy.is_some() || self.wanted.as_ref().is_some_and(|w| !self.holds(w))
    }

    fn index(&self, key: &Key) -> Option<usize> {
        self.held.iter().position(|e| &e.key == key)
    }

    fn holds(&self, key: &Key) -> bool {
        self.held.iter().any(|e| &e.key == key)
    }

    /// Asks for `keys`, the selected file first, replacing the requests not yet started. Only a move to another file
    /// waits for `REST` during a run. Direct transmission costs tens of ms per image, so it gets only the selected
    /// file. Frees, into `out`, previews of another size or theme.
    pub fn want(&mut self, keys: Vec<Key>, job: (f64, &'static Theme, bool, bool), out: &mut String, now: Instant) {
        let (scale, theme, smooth, display_p3) = job;
        let Some(first) = keys.first().cloned() else { return };
        let same = |e: &Entry| (e.key.width, e.key.height, e.key.cell_h, e.key.theme) == (first.width, first.height, first.cell_h, first.theme);
        let (keep, stale): (Vec<Entry>, Vec<Entry>) = std::mem::take(&mut self.held).into_iter().partition(same);
        self.held = keep;
        for e in &stale {
            self.free_entry(e, out);
        }
        let n = if self.medium.inline() || !self.ahead { 1 } else { keys.len() };
        let mut q = self.shared.q.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.wanted.as_ref() != Some(&first) {
            // A scroll within the same file isn't a move: it neither waits nor resets the move's state.
            let scroll = self.wanted.as_ref().is_some_and(|w| w.same_file(&first));
            let run = !scroll && self.moved.is_some_and(|t| now.saturating_duration_since(t) < REST);
            if !scroll {
                // A failure can be passing, such as a file mid-save, so it gets another try on the next visit.
                self.held.retain(|e| !e.tiles.is_empty() || e.key == first);
                self.moved = Some(now);
                self.unfit.clear();
            }
            self.wanted = Some(first);
            q.round += 1;
            q.jobs.clear();
            q.rest_until = run.then(|| now + REST);
        }
        let round = q.round;
        // The list filling in can change the neighbors of the same selection.
        q.jobs.retain(|j| keys.contains(&j.key));
        for (i, key) in keys.into_iter().take(n).enumerate() {
            if i > 0 && self.unfit.contains(&key) {
                continue;
            }
            let busy = q.busy.as_ref().is_some_and(|(k, r, drawing)| k == &key && (*drawing || *r == round));
            let asked = busy || q.jobs.iter().any(|j| j.key == key);
            if !self.holds(&key) && !asked {
                q.jobs.push(Job { key, round, scale, theme, smooth, display_p3 });
            }
        }
        drop(q);
        self.shared.cv.notify_all();
    }

    /// The part of `key`'s file to draw for the screen `at` device px down: the current one while it covers the
    /// screen, else a new one mostly ahead of the scroll, as tall as the budget allows, or one screen tall if the
    /// terminal couldn't hold it.
    pub fn aim(&self, key: Key, at: u32) -> Key {
        let (h, ch) = (key.height, key.cell_h.max(1));
        let screen = key.width as usize * h as usize * 4;
        let span = (self.limit / 2 / screen.max(1)).clamp(1, SCREENS as usize) as u32 * h;
        let behind = if span > h { h / 3 / ch * ch } else { 0 };
        let margin = behind / 2 / ch * ch;
        let failed = |k: &Key| self.held.iter().any(|e| &e.key == k && e.tiles.is_empty());
        let end = self.held.iter().filter(|e| e.key.same_file(&key)).find_map(|e| e.end);
        let covers = |from: u32, to: u32| from <= at.saturating_sub(margin) && (to >= at + h + margin || end.is_some_and(|e| to >= e.max(h)));
        let wanted = self.wanted.iter().filter(|w| w.same_file(&key) && !failed(w)).map(|w| (w, w.top, w.top + w.span));
        let held = self.held.iter().rev().filter(|e| !e.tiles.is_empty() && e.key.same_file(&key)).map(|e| (&e.key, e.from, e.from + e.drawn));
        let parts: Vec<(&Key, u32, u32)> = wanted.chain(held).collect();
        let found = if at == 0 { parts.iter().find(|p| p.1 == 0) } else { parts.iter().find(|p| covers(p.1, p.2)) };
        if let Some((k, _, _)) = found {
            return (*k).clone();
        }
        if at == 0 {
            return key;
        }
        // Up when the screen is in the top half of the part it leaves.
        let up = parts.first().is_some_and(|p| at + h / 2 < p.1.midpoint(p.2));
        let top = if up { (at + h + behind).saturating_sub(span) } else { at.saturating_sub(behind) } / ch * ch;
        let k = Key { top, span, ..key };
        if failed(&k) { Key { top: at / ch * ch, span: h, ..k } } else { k }
    }

    /// How far down a screen can start, in device px, and whether that is the file's end. Until the end is drawn,
    /// it is a wheel tick past the drawn part near `at`, so the scroll asks for more. None before anything is drawn.
    pub fn reach(&self, key: &Key, at: u32) -> Option<(u32, bool)> {
        let parts: Vec<&Entry> = self.held.iter().filter(|e| !e.tiles.is_empty() && e.key.same_file(key)).collect();
        if let Some(end) = parts.iter().find_map(|e| e.end) {
            return Some((end.saturating_sub(key.height), true));
        }
        let near = parts.iter().filter(|e| e.from <= at + key.height && e.from + e.drawn >= at);
        near.map(|e| (e.from + e.drawn).saturating_sub(key.height) + super::app::WHEEL * key.cell_h).max().map(|px| (px, false))
    }

    /// Keeps the selected file's text at the top across a new size or theme, and returns where to show it in device
    /// px: a guess until the redraw lands. A change in `rows`, the scroll, drops it.
    pub fn follow(&mut self, key: &Key, scale: f64, rows: u32) -> Option<u32> {
        let ch = key.cell_h.max(1);
        if self.kept.as_ref().is_some_and(|k| (&k.path, k.mtime) != (&key.path, key.mtime)) {
            self.kept = None;
        }
        let Some(kept) = &self.kept else {
            if !self.own || self.top == 0 {
                return None;
            }
            let e = self.shown.as_ref().and_then(|s| self.held.iter().find(|e| &e.key == s))?;
            if (&e.key.path, e.key.mtime) != (&key.path, key.mtime) || e.key.same_file(key) {
                return None;
            }
            let css = f64::from(self.top) / e.scale;
            let at = position::capture(&e.blocks, css)?;
            let guess = (css * scale).round() as u32;
            crate::trace::log(format_args!("preview anchor file={} line={} top={guess} ", key.path.display(), at.line));
            self.kept = Some(Kept { path: key.path.clone(), mtime: key.mtime, at, rows: guess / ch });
            return Some(guess);
        };
        let e = self.held.iter().rev().find(|e| e.key.same_file(key) && !e.tiles.is_empty() && !e.blocks.is_empty())?;
        let at = kept.at;
        if rows != kept.rows {
            self.kept = None;
            return None;
        }
        // The text wrapped past the lines drawn: look further down.
        if e.end.is_none() && !e.blocks.iter().any(|b| b.end >= at.line) {
            let px = (e.blocks.iter().map(|b| b.top + b.height).fold(0.0, f64::max) * e.scale) as u32 / ch * ch;
            crate::trace::log(format_args!("preview anchor file={} line={} top={px} further", key.path.display(), at.line));
            if let Some(k) = &mut self.kept {
                k.rows = px / ch;
            }
            return Some(px);
        }
        self.kept = None;
        let px = (position::restore(&e.blocks, at)? * e.scale).round() as u32;
        crate::trace::log(format_args!("preview settled file={} line={} top={} ", key.path.display(), at.line, px / ch * ch));
        Some(px)
    }

    /// Returns whether `current`'s preview arrived.
    pub fn receive(&mut self, current: Option<&Key>, bytes: &mut Vec<u8>, cmds: &mut String) -> bool {
        let mut got = false;
        while let Ok(done) = self.rx.try_recv() {
            let now = current.is_some_and(|c| c.same_file(&done.key));
            if self.holds(&done.key) || (self.medium.inline() && !now) {
                continue;
            }
            got |= now;
            let Some(Drawn { from, end, blocks, tiles }) = done.drawn else {
                self.held.push(Entry::failed(done.key));
                continue;
            };
            let need: usize = tiles.iter().map(|(_, s)| s.len()).sum();
            // Oldest first. A neighbor never evicts the preview on screen or the selected file's.
            let shown = self.shown.clone();
            let keep = |k: &Key| !now && (shown.as_ref() == Some(k) || current.is_some_and(|c| c.same_file(k)));
            if !now {
                let kept = self.held.iter().filter(|e| keep(&e.key));
                let (n, bytes) = kept.fold((0, 0), |(n, b), e| (n + 1, b + e.bytes));
                if n >= KEEP || bytes + need > self.limit {
                    self.unfit.push(done.key);
                    continue;
                }
            }
            while self.held.len() >= KEEP || self.bytes() + need > self.limit {
                let Some(i) = self.held.iter().position(|e| !keep(&e.key)) else { break };
                let e = self.held.remove(i);
                self.free_entry(&e, cmds);
            }
            let mut ids = vec![];
            for (h, shm) in tiles {
                let id = self.next_id;
                self.next_id = match self.next_id.wrapping_add(1) {
                    0 | kitty::END_CHECK => 1,
                    n => n,
                };
                self.seq += 1;
                let width = done.key.width as usize;
                self.medium = kitty::transmit(bytes, self.medium, id, width, h as usize, shm, self.seq);
                crate::trace::log(format_args!("preview sent id={id} {width}x{h} medium={:?} file={}", self.medium, done.key.path.display()));
                ids.push((id, h));
            }
            let drawn = ids.iter().map(|&(_, h)| h).sum();
            self.held.push(Entry { key: done.key, tiles: ids, bytes: need, from, drawn, end, scale: done.scale, blocks });
        }
        got
    }

    fn bytes(&self) -> usize {
        self.held.iter().map(|e| e.bytes).sum()
    }

    fn free_entry(&mut self, e: &Entry, out: &mut String) {
        for &(id, _) in &e.tiles {
            kitty::free(out, id);
            self.placed.retain(|&p| p != id);
        }
    }

    /// Places `key`'s preview `at` device px down the file. Until it is ready, the nearest drawn part of the file, or
    /// else the last file's screen, stays, so the preview never flashes empty.
    pub fn place(&mut self, key: Option<&Key>, at: u32, area: Area, out: &mut String) {
        // The entry, and whether it holds the selected file's own screen.
        let pick = key.and_then(|k| {
            let part = |e: &Entry| !e.tiles.is_empty() && e.key.same_file(k);
            let covers = |e: &Entry| part(e) && e.from <= at && e.from + e.drawn >= at + k.height;
            if let Some(i) = self.index(k).or_else(|| self.held.iter().rposition(covers)) {
                return Some((i, true));
            }
            let i = self.shown.as_ref().and_then(|s| self.index(s))?;
            let e = &self.held[i].key;
            if !e.same_file(k) {
                return ((e.width, e.height) == (k.width, k.height)).then_some((i, false));
            }
            // While it scrolls, the part nearest the screen, the newest of those as near.
            let gap = |e: &Entry| e.from.saturating_sub(at).max((at + k.height).saturating_sub(e.from + e.drawn));
            let near = self.held.iter().enumerate().rev().filter(|(_, e)| part(e)).min_by_key(|(_, e)| gap(e));
            near.filter(|_| self.own).map(|(i, _)| (i, true))
        });
        // Once a part covers the screen, the file's other parts are freed, except its top screen for a return.
        let pick = match (pick, key) {
            (Some((i, true)), Some(k)) if !self.held[i].tiles.is_empty() && self.held[i].from <= at && self.held[i].from + self.held[i].drawn >= at + k.height => {
                let (chosen, top) = (self.held[i].key.clone(), self.held[i].from == 0);
                let (gone, keep): (Vec<Entry>, Vec<Entry>) = std::mem::take(&mut self.held).into_iter().partition(|e| e.key.same_file(k) && e.key != chosen && (e.from > 0 || top));
                self.held = keep;
                for e in &gone {
                    self.free_entry(e, out);
                }
                self.index(&chosen).map(|i| (i, true))
            }
            (p, _) => p,
        };
        // The file shown moves to the end, the last to go.
        let shown = match pick {
            Some((i, own)) => {
                let e = self.held.remove(i);
                self.shown = (!e.tiles.is_empty()).then(|| e.key.clone());
                self.own = own && self.shown.is_some();
                self.held.push(e);
                self.held.last().map(|e| (e, own))
            }
            None => {
                (self.shown, self.own) = (None, false);
                None
            }
        };
        // The selected file shows at the scroll, and the last file stays where it was.
        let (parts, top) = match (shown, key) {
            (Some((e, own)), Some(k)) => {
                let top = if own { at } else { self.top }.clamp(e.from, (e.from + e.drawn).saturating_sub(k.height).max(e.from));
                (crop(&e.tiles, e.from, top, k.height), top)
            }
            _ => (vec![], 0),
        };
        self.top = top;
        for &p in &self.placed {
            if !parts.iter().any(|&(id, ..)| id == p) {
                kitty::unplace(out, p);
            }
        }
        self.placed.clear();
        let Some(k) = key else { return };
        if let (Some(sh), Some(e)) = (&self.shown, self.held.last()) {
            let line = position::capture(&e.blocks, f64::from(top + k.cell_h - 1) / e.scale).map_or(0, |a| a.line);
            crate::trace::log(format_args!("preview placed file={} for={} top={top} from={} px={} line={line}", sh.path.display(), k.path.display(), e.from, e.drawn));
        }
        let ch = k.cell_h.max(1);
        for (id, dy, y, height) in parts {
            kitty::place(out, &Place { id, row: u32::from(area.row) + dy / ch, col: u32::from(area.col), y, width: k.width, height, cols: u32::from(area.cols), rows: height / ch, z: 0 });
            self.placed.push(id);
        }
    }

    pub fn free_all(&mut self, out: &mut String) {
        for e in std::mem::take(&mut self.held) {
            self.free_entry(&e, out);
        }
        self.placed.clear();
        (self.shown, self.wanted, self.top, self.own, self.kept) = (None, None, 0, false, None);
        self.dropped.clear();
        self.unfit.clear();
        let mut q = self.shared.q.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        q.jobs.clear();
        q.round += 1;
        q.rest_until = None;
        drop(q);
        self.shared.cv.notify_all();
    }

    /// Drops previews that finished after the list closed, unsent.
    pub fn discard(&mut self) {
        while self.rx.try_recv().is_ok() {}
    }

    /// The terminal dropped image `id`. Dropped once, as a screen clear does, the preview is drawn again. Dropped
    /// twice, the terminal can't hold it, so it shows as a file that can't be drawn rather than looping.
    pub fn lost(&mut self, id: u32, out: &mut String) -> bool {
        let Some(i) = self.held.iter().position(|e| e.tiles.iter().any(|&(t, _)| t == id)) else { return false };
        let e = self.held.remove(i);
        self.limit = self.limit.min(self.bytes().saturating_add(e.bytes).saturating_sub(1)).max(e.bytes);
        crate::trace::log(format_args!("preview gone id={id} file={} limit={}", e.key.path.display(), self.limit));
        self.free_entry(&e, out);
        if self.dropped.contains(&e.key) {
            self.held.push(Entry::failed(e.key));
        } else {
            self.dropped.push(e.key);
        }
        true
    }
}

pub fn key(path: &Path, mtime: SystemTime, area: Area, cell_w: u32, cell_h: u32, theme: &'static Theme) -> Key {
    Key {
        path: path.to_path_buf(),
        mtime,
        width: u32::from(area.cols) * cell_w,
        max_width: crate::config::get().max_width.px(cell_w),
        height: u32::from(area.rows) * cell_h,
        cell_h,
        theme: std::ptr::from_ref(theme) as usize,
        config: std::ptr::from_ref(crate::config::get()) as usize,
        top: 0,
        span: u32::from(area.rows) * cell_h,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_keeps_the_top_and_the_link_definitions() {
        let mut src: String = (0..100).map(|i| format!("line {i} [a][r]\n")).collect();
        src.push_str("[r]: https://example.com\n   [^1]: a note\n    [code]: not a definition\n");
        let cut = head(&src, 280.0).unwrap();
        assert!(cut.starts_with("line 0 "));
        assert!(cut.contains("line 39 ") && !cut.contains("line 40 "));
        assert!(cut.contains("[r]: https://example.com") && cut.contains("[^1]: a note"));
        assert!(!cut.contains("[code]"));
    }

    #[test]
    fn an_offline_engine_requests_no_remote_image() {
        let th = crate::theme::builtin("github-light").unwrap();
        let e = Engine::new(400.0, 2.0, true);
        e.set_offline(true);
        e.load("![badge](https://example.com/never-fetched.svg)\n", Path::new("."), e.frame(), th, crate::render::doc::Callouts::Github);
        assert_eq!(e.pending_images(), 0);
        let online = Engine::new(400.0, 2.0, true);
        online.load("![badge](https://example.invalid/b.svg)\n", Path::new("."), online.frame(), th, crate::render::doc::Callouts::Github);
        assert_eq!(online.pending_images(), 1);
    }

    #[test]
    fn a_short_file_is_not_cut() {
        assert_eq!(head("# Title\n\nshort\n", 850.0), None);
    }

    fn key(name: &str) -> Key {
        Key { path: PathBuf::from(name), mtime: SystemTime::UNIX_EPOCH, width: 400, max_width: u32::MAX, height: 170, cell_h: 17, theme: 0, config: 0, top: 0, span: 170 }
    }

    #[test]
    fn previews_render_off_the_main_thread_and_stay_until_evicted() {
        let dir = std::env::temp_dir().join(format!("mddog-preview-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (wake, events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 300 << 20, 5000, true);
        let th = crate::theme::builtin("github-light").unwrap();
        let keys: Vec<Key> = (0..KEEP + 1)
            .map(|i| {
                let f = dir.join(format!("{i}.md"));
                std::fs::write(&f, format!("# File {i}\n\n![badge](https://example.invalid/b{i}.svg)\n")).unwrap();
                Key { path: f, ..key("") }
            })
            .collect();
        let (mut bytes, mut cmds) = (vec![], String::new());
        for k in &keys {
            p.want(vec![k.clone()], (2.0, th, true, false), &mut String::new(), Instant::now());
            settle(&p, &events);
            assert!(p.receive(Some(k), &mut bytes, &mut cmds));
        }
        // 170 px in one tile, and the first file evicted to keep KEEP.
        assert_eq!(p.held.len(), KEEP);
        assert!(!p.holds(&keys[0]) && p.holds(&keys[KEEP]));
        assert!(cmds.contains("a=d,d=I,i=5000,"), "{cmds}");
        let mut out = String::new();
        p.place(Some(&keys[KEEP]), 0, Area { col: 50, row: 3, cols: 20, rows: 10 }, &mut out);
        assert!(out.contains(&format!("a=p,i={},", 5000 + KEEP)) && out.contains("c=20,r=10"), "{out}");
        p.place(None, 0, Area { col: 50, row: 3, cols: 20, rows: 10 }, &mut out);
        assert!(out.contains(&format!("a=d,d=i,i={},p=1", 5000 + KEEP)), "{out}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_missing_file_is_asked_for_once() {
        let (wake, events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 300 << 20, 1, true);
        let th = crate::theme::builtin("github-light").unwrap();
        let k = key("/nonexistent/a.md");
        p.want(vec![k.clone()], (2.0, th, true, false), &mut String::new(), Instant::now());
        settle(&p, &events);
        let (mut bytes, mut cmds) = (vec![], String::new());
        assert!(p.receive(Some(&k), &mut bytes, &mut cmds));
        assert!(bytes.is_empty());
        p.want(vec![k.clone()], (2.0, th, true, false), &mut String::new(), Instant::now());
        assert!(p.shared.q.lock().unwrap().jobs.is_empty());
    }

    fn files(tag: &str, n: usize) -> (PathBuf, Vec<Key>) {
        let dir = std::env::temp_dir().join(format!("mddog-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let keys = (0..n)
            .map(|i| {
                let f = dir.join(format!("{i}.md"));
                std::fs::write(&f, format!("# File {i}\n")).unwrap();
                Key { path: f, ..key("") }
            })
            .collect();
        (dir, keys)
    }

    fn settle(p: &Preview, events: &Receiver<Event>) -> usize {
        let (late, mut arrived) = (Instant::now() + Duration::from_secs(60), 0);
        let idle = |q: &Queue| q.jobs.is_empty() && q.busy.is_none();
        while !idle(&p.shared.q.lock().unwrap()) {
            assert!(Instant::now() < late, "the preview worker never finished");
            arrived += usize::from(events.recv_timeout(Duration::from_millis(5)).is_ok());
        }
        arrived + events.try_iter().count()
    }

    fn arrivals(p: &mut Preview, events: &Receiver<Event>) -> Vec<PathBuf> {
        settle(p, events);
        let before: Vec<Key> = p.held.iter().map(|e| e.key.clone()).collect();
        p.receive(None, &mut vec![], &mut String::new());
        p.held.iter().filter(|e| !before.contains(&e.key)).map(|e| e.key.path.clone()).collect()
    }

    #[test]
    fn over_direct_transmission_only_the_selected_file_draws() {
        let (dir, keys) = files("direct", 3);
        let (wake, events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Direct, 300 << 20, 1, true);
        let th = crate::theme::builtin("github-light").unwrap();
        p.want(keys.clone(), (2.0, th, true, false), &mut String::new(), Instant::now());
        assert_eq!(settle(&p, &events), 1, "no neighbor drawn ahead");
        assert!(p.receive(Some(&keys[0]), &mut vec![], &mut String::new()));
        assert_eq!(p.held.len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_selected_file_draws_first_even_with_neighbors_queued() {
        let (dir, keys) = files("first", 3);
        let (wake, events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 300 << 20, 1, true);
        let th = crate::theme::builtin("github-light").unwrap();
        p.want(keys.clone(), (2.0, th, true, false), &mut String::new(), Instant::now());
        let got = arrivals(&mut p, &events);
        assert_eq!(got, keys.iter().map(|k| k.path.clone()).collect::<Vec<_>>());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_lost_preview_is_drawn_again_for_the_same_selection() {
        let (dir, keys) = files("lost", 1);
        let (wake, events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 300 << 20, 1, true);
        let th = crate::theme::builtin("github-light").unwrap();
        p.want(keys.clone(), (2.0, th, true, false), &mut String::new(), Instant::now());
        assert_eq!(arrivals(&mut p, &events).len(), 1);
        assert!(p.lost(p.held[0].tiles[0].0, &mut String::new()));
        p.want(keys.clone(), (2.0, th, true, false), &mut String::new(), Instant::now());
        assert_eq!(arrivals(&mut p, &events), vec![keys[0].path.clone()]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_last_preview_stays_until_the_next_one_is_ready() {
        let (dir, keys) = files("stays", 2);
        let (wake, events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 300 << 20, 1, true);
        let th = crate::theme::builtin("github-light").unwrap();
        p.want(vec![keys[0].clone()], (2.0, th, true, false), &mut String::new(), Instant::now());
        arrivals(&mut p, &events);
        let area = Area { col: 0, row: 3, cols: 50, rows: 10 };
        let mut out = String::new();
        p.place(Some(&keys[0]), 0, area, &mut out);
        let a = p.held[0].tiles[0].0;
        // keys[1] isn't drawn yet: keys[0]'s preview stays, placed again, and nothing is taken down.
        let mut out = String::new();
        p.place(Some(&keys[1]), 0, area, &mut out);
        assert!(out.contains(&format!("a=p,i={a},")), "{out}");
        assert!(!out.contains("a=d"), "{out}");
        // Hidden, or a file that can't be drawn, takes it down.
        let mut out = String::new();
        p.place(None, 0, area, &mut out);
        assert!(out.contains(&format!("a=d,d=i,i={a},p=1")), "{out}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn while_keys_repeat_only_the_file_where_the_selection_rests_draws() {
        let (dir, keys) = files("rests", 5);
        let (wake, events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 300 << 20, 1, true);
        let th = crate::theme::builtin("github-light").unwrap();
        // A key repeat every 30 ms, as macOS's fastest setting sends. Given times, not sleeps, so a busy machine
        // can't stretch a gap past `REST`.
        let t0 = Instant::now();
        for (i, k) in (0u32..).zip(&keys) {
            p.want(vec![k.clone()], (2.0, th, true, false), &mut String::new(), t0 + Duration::from_millis(30) * i);
        }
        let got = arrivals(&mut p, &events);
        assert!(got.contains(&keys[4].path), "the resting file draws: {got:?}");
        assert!(keys[1..4].iter().all(|k| !got.contains(&k.path)), "the files passed don't: {got:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_move_after_a_pause_draws_at_once() {
        let (dir, keys) = files("pause", 2);
        let (wake, events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 300 << 20, 1, true);
        let th = crate::theme::builtin("github-light").unwrap();
        let t0 = Instant::now();
        p.want(vec![keys[0].clone()], (2.0, th, true, false), &mut String::new(), t0);
        arrivals(&mut p, &events);
        p.want(vec![keys[1].clone()], (2.0, th, true, false), &mut String::new(), t0 + REST * 2);
        assert!(p.shared.q.lock().unwrap().rest_until.is_none(), "no wait after a pause");
        assert_eq!(arrivals(&mut p, &events), vec![keys[1].path.clone()]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn after_a_run_of_moves_the_resting_file_draws_then_its_neighbors() {
        let (dir, keys) = files("run", 8);
        let (wake, events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 300 << 20, 1, true);
        let th = crate::theme::builtin("github-light").unwrap();
        // Each move asks for the selection and both neighbors, and the list draws twice per move, as a key and
        // the arrival of a batch of files can both redraw it.
        let t0 = Instant::now();
        for i in 1..7 {
            let around = vec![keys[i].clone(), keys[i + 1].clone(), keys[i - 1].clone()];
            for _ in 0..2 {
                p.want(around.clone(), (2.0, th, true, false), &mut String::new(), t0 + Duration::from_millis(60) * i as u32);
            }
        }
        let got = arrivals(&mut p, &events);
        let tail: Vec<PathBuf> = got.iter().rev().take(3).rev().cloned().collect();
        assert_eq!(tail, vec![keys[6].path.clone(), keys[7].path.clone(), keys[5].path.clone()], "{got:?}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn closing_the_list_drops_queued_previews_and_sends_none_that_finish_later() {
        let (dir, keys) = files("close", 3);
        let (wake, events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 300 << 20, 1, true);
        let th = crate::theme::builtin("github-light").unwrap();
        p.want(keys, (2.0, th, true, false), &mut String::new(), Instant::now());
        p.free_all(&mut String::new());
        assert!(p.shared.q.lock().unwrap().jobs.is_empty(), "queued jobs dropped");
        // A job already drawing still finishes: the closed list drains it without sending anything.
        settle(&p, &events);
        let mut bytes = vec![];
        p.discard();
        assert!(p.held.is_empty() && bytes.is_empty());
        assert!(!p.receive(None, &mut bytes, &mut String::new()));
        assert!(bytes.is_empty(), "nothing left to send");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_preview_reads_only_the_start_of_a_big_file() {
        let dir = std::env::temp_dir().join(format!("mddog-big-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("big.md");
        // One line, far longer than any screen, ending in a 3-byte char split by the cap.
        let mut text = "# Big\n\n".to_string();
        while text.len() < READ_CAP * 3 {
            text.push_str("word € ");
        }
        std::fs::write(&f, &text).unwrap();
        let src = read_start(&f).unwrap();
        assert!(src.len() <= READ_CAP, "{}", src.len());
        assert!(src.starts_with("# Big") && !src.ends_with('\u{FFFD}'));
        assert_eq!(read_start(&dir.join("missing.md")), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_dropped_tile_frees_its_siblings_and_a_preview_dropped_twice_stops() {
        let (dir, keys) = files("dropped", 1);
        // Tall enough for two tiles: one tile holds at most `TILE_BYTES` of pixels.
        let k = Key { height: 17 * 400, span: 17 * 400, ..keys[0].clone() };
        let (wake, events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 300 << 20, 1, true);
        let th = crate::theme::builtin("github-light").unwrap();
        p.want(vec![k.clone()], (2.0, th, true, false), &mut String::new(), Instant::now());
        arrivals(&mut p, &events);
        let ids: Vec<u32> = p.held[0].tiles.iter().map(|t| t.0).collect();
        assert_eq!(ids.len(), 2);
        let mut out = String::new();
        assert!(p.lost(ids[0], &mut out));
        assert!(out.contains(&format!("a=d,d=I,i={},", ids[1])), "the sibling is freed: {out}");
        // Dropped once, as a screen clear does, it is drawn again.
        p.want(vec![k.clone()], (2.0, th, true, false), &mut String::new(), Instant::now());
        settle(&p, &events);
        let mut bytes = vec![];
        assert!(p.receive(Some(&k), &mut bytes, &mut String::new()));
        assert!(!bytes.is_empty() && !p.failed(&k));
        // Dropped again, the terminal can't hold it: it shows as a file that can't be drawn, rather than being
        // sent and dropped over and over.
        let id = p.held[0].tiles[0].0;
        assert!(p.lost(id, &mut String::new()));
        assert!(p.failed(&k));
        p.want(vec![k.clone()], (2.0, th, true, false), &mut String::new(), Instant::now());
        assert_eq!(settle(&p, &events), 0, "not drawn again");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_terminal_slow_with_images_draws_no_neighbors_ahead() {
        let (dir, keys) = files("ahead", 3);
        let (wake, events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 300 << 20, 1, false);
        let th = crate::theme::builtin("github-light").unwrap();
        p.want(keys.clone(), (2.0, th, true, false), &mut String::new(), Instant::now());
        assert_eq!(arrivals(&mut p, &events), vec![keys[0].path.clone()]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn new_neighbors_replace_queued_ones_and_the_shown_preview_is_never_evicted() {
        let (dir, keys) = files("neighbors", KEEP + 4);
        let (wake, events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 300 << 20, 1, true);
        let th = crate::theme::builtin("github-light").unwrap();
        let job = (2.0, th, true, false);
        // A move during a run, so the selected file waits out the rest and its neighbors stay queued.
        p.want(vec![keys[1].clone()], job, &mut String::new(), Instant::now());
        p.want(vec![keys[0].clone(), keys[2].clone(), keys[3].clone()], job, &mut String::new(), Instant::now());
        // The list fills in: same selection, other neighbors.
        p.want(vec![keys[0].clone(), keys[4].clone(), keys[5].clone()], job, &mut String::new(), Instant::now());
        let queued: Vec<PathBuf> = p.shared.q.lock().unwrap().jobs.iter().map(|j| j.key.path.clone()).collect();
        assert!(!queued.contains(&keys[2].path) && !queued.contains(&keys[3].path), "{queued:?}");
        assert!(queued.ends_with(&[keys[4].path.clone(), keys[5].path.clone()]), "{queued:?}");
        settle(&p, &events);
        p.receive(None, &mut vec![], &mut String::new());
        let area = Area { col: 0, row: 3, cols: 20, rows: 10 };
        p.place(Some(&keys[0]), 0, area, &mut String::new());
        // Fill the cache past KEEP while keys[0] stays on screen, then place nothing new.
        for k in &keys[6..] {
            p.want(vec![keys[0].clone(), k.clone()], job, &mut String::new(), Instant::now());
            settle(&p, &events);
            p.receive(None, &mut vec![], &mut String::new());
        }
        assert!(p.holds(&keys[0]), "the preview on screen stays");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_outgoing_preview_makes_room_for_the_selected_one() {
        let (dir, keys) = files("outgoing", 2);
        let (wake, events) = mpsc::channel();
        // Room for one preview: 400x170 px of RGBA.
        let mut p = Preview::new(wake, Medium::Shm, 400 * 170 * 4, 1, true);
        let th = crate::theme::builtin("github-light").unwrap();
        let area = Area { col: 0, row: 3, cols: 20, rows: 10 };
        p.want(vec![keys[0].clone()], (2.0, th, true, false), &mut String::new(), Instant::now());
        settle(&p, &events);
        p.receive(Some(&keys[0]), &mut vec![], &mut String::new());
        p.place(Some(&keys[0]), 0, area, &mut String::new());
        p.want(vec![keys[1].clone()], (2.0, th, true, false), &mut String::new(), Instant::now() + REST);
        settle(&p, &events);
        let mut cmds = String::new();
        assert!(p.receive(Some(&keys[1]), &mut vec![], &mut cmds));
        assert!(!p.holds(&keys[0]) && p.holds(&keys[1]), "only one fits");
        assert!(cmds.contains("a=d,d=I,"), "{cmds}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_neighbor_that_does_not_fit_beside_the_shown_preview_is_not_sent() {
        let (dir, keys) = files("nofit", 2);
        let (wake, events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 400 * 170 * 4, 1, true);
        let th = crate::theme::builtin("github-light").unwrap();
        p.want(vec![keys[0].clone(), keys[1].clone()], (2.0, th, true, false), &mut String::new(), Instant::now());
        settle(&p, &events);
        p.receive(Some(&keys[0]), &mut vec![], &mut String::new());
        p.place(Some(&keys[0]), 0, Area { col: 0, row: 3, cols: 20, rows: 10 }, &mut String::new());
        assert!(p.holds(&keys[0]) && !p.holds(&keys[1]) && !p.failed(&keys[1]));
        // Asked again for the same selection, it isn't drawn again just to be dropped again.
        p.want(vec![keys[0].clone(), keys[1].clone()], (2.0, th, true, false), &mut String::new(), Instant::now());
        assert!(p.shared.q.lock().unwrap().jobs.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn preview_temp_files_are_numbered_apart_from_the_page_s() {
        let (wake, _events) = mpsc::channel();
        assert!(Preview::new(wake, Medium::Temp, 300 << 20, 1, true).seq >= 1 << 40);
    }

    fn long_file(tag: &str, n: usize) -> (PathBuf, Key) {
        let dir = std::env::temp_dir().join(format!("mddog-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("long.md");
        std::fs::write(&f, (0..n).map(|i| format!("line {i}\n\n")).collect::<String>()).unwrap();
        (dir, Key { path: f, ..key("") })
    }

    fn arrive(p: &mut Preview, events: &Receiver<Event>, current: &Key) -> String {
        settle(p, events);
        let mut cmds = String::new();
        assert!(p.receive(Some(current), &mut vec![], &mut cmds));
        cmds
    }

    #[test]
    fn a_tile_crop_shows_only_the_rows_on_screen() {
        assert_eq!(crop(&[(1, 340), (2, 340)], 170, 408, 170), vec![(1, 0, 238, 102), (2, 102, 0, 68)]);
        assert_eq!(crop(&[(1, 340), (2, 340)], 170, 527, 170), vec![(2, 0, 17, 170)]);
        assert_eq!(crop(&[(1, 340)], 170, 0, 170), vec![]);
    }

    #[test]
    fn a_scroll_aims_at_a_window_and_keeps_it_while_it_covers() {
        let (wake, _events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 300 << 20, 1, true);
        let th = crate::theme::builtin("github-light").unwrap();
        let job = (2.0, th, true, false);
        let k = key("/nonexistent/a.md");
        assert_eq!(p.aim(k.clone(), 0), k);
        let aimed = p.aim(k.clone(), 34);
        assert_eq!((aimed.top, aimed.span), (0, 510));
        p.want(vec![aimed.clone()], job, &mut String::new(), Instant::now());
        assert_eq!(p.aim(k.clone(), 51), aimed);
        // Near the bottom of the part, the next one lies mostly below: a third of a screen behind.
        let down = p.aim(k.clone(), 340);
        assert_eq!((down.top, down.span), (340 - 51, 510));
        // Near the top of a part, scrolling up, the next one lies mostly above.
        let low = Key { top: 1700, ..aimed };
        p.want(vec![low], job, &mut String::new(), Instant::now());
        let up = p.aim(k.clone(), 1649);
        assert_eq!((up.top, up.span), (1649 + 170 + 51 - 510, 510));
        let (wake, _events) = mpsc::channel();
        let small = Preview::new(wake, Medium::Shm, 400 * 170 * 4 * 2, 1, true);
        assert_eq!(small.aim(k.clone(), 34).span, k.height);
    }

    #[test]
    fn a_part_the_terminal_could_not_hold_is_asked_for_one_screen_tall() {
        let (wake, _events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 300 << 20, 1, true);
        let k = key("/nonexistent/a.md");
        let tall = p.aim(k.clone(), 34);
        p.held.push(Entry::failed(tall.clone()));
        p.wanted = Some(tall);
        assert_eq!(p.aim(k.clone(), 0), k);
        assert_eq!(p.aim(k.clone(), 34), Key { top: 34, ..k });
    }

    #[test]
    fn a_scrolled_preview_draws_a_window_and_places_the_rows_at_the_offset() {
        let (dir, k) = long_file("window", 400);
        let (wake, events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 300 << 20, 1, true);
        let th = crate::theme::builtin("github-light").unwrap();
        let aimed = p.aim(k.clone(), 34);
        p.want(vec![aimed.clone()], (2.0, th, true, false), &mut String::new(), Instant::now());
        arrive(&mut p, &events, &k);
        let mut out = String::new();
        p.place(Some(&aimed), 34, Area { col: 0, row: 3, cols: 20, rows: 10 }, &mut out);
        assert!(out.contains("y=34,") && out.contains("h=170,c=20,r=10"), "{out}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_shorter_preview_stays_until_the_window_is_drawn() {
        let (dir, k) = long_file("shorter", 400);
        let (wake, events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 300 << 20, 1, true);
        let th = crate::theme::builtin("github-light").unwrap();
        let area = Area { col: 0, row: 3, cols: 20, rows: 10 };
        p.want(vec![k.clone()], (2.0, th, true, false), &mut String::new(), Instant::now());
        arrive(&mut p, &events, &k);
        p.place(Some(&k), 0, area, &mut String::new());
        let first = p.held[0].tiles[0].0;
        let aimed = p.aim(k.clone(), 34);
        assert_ne!(aimed, k);
        p.want(vec![aimed.clone()], (2.0, th, true, false), &mut String::new(), Instant::now());
        let mut out = String::new();
        p.place(Some(&aimed), 34, area, &mut out);
        assert!(out.contains(&format!("a=p,i={first},")) && out.contains("y=0,") && !out.contains("a=d"), "{out}");
        arrive(&mut p, &events, &k);
        let mut out = String::new();
        p.place(Some(&aimed), 34, area, &mut out);
        assert!(out.contains("y=34,") && out.contains(&format!("a=d,d=I,i={first},")), "{out}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_return_to_a_scrolled_file_shows_its_top_screen() {
        let (dir, k) = long_file("return", 400);
        let b = Key { path: dir.join("b.md"), ..k };
        let (wake, events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 300 << 20, 1, true);
        let th = crate::theme::builtin("github-light").unwrap();
        let area = Area { col: 0, row: 3, cols: 20, rows: 10 };
        p.want(vec![k.clone()], (2.0, th, true, false), &mut String::new(), Instant::now());
        arrive(&mut p, &events, &k);
        p.place(Some(&k), 0, area, &mut String::new());
        let deep = p.aim(k.clone(), 1700);
        p.want(vec![deep.clone()], (2.0, th, true, false), &mut String::new(), Instant::now());
        arrive(&mut p, &events, &k);
        p.place(Some(&deep), 1700, area, &mut String::new());
        assert!(p.holds(&k), "the top screen stays held");
        p.place(Some(&b), 0, area, &mut String::new());
        let mut out = String::new();
        p.place(Some(&k), 0, area, &mut out);
        assert!(p.shown() == Some(&k) && out.contains("y=0,"), "{out}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn while_it_scrolls_the_part_nearest_the_screen_shows() {
        let (dir, k) = long_file("nearest", 400);
        let (wake, events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 300 << 20, 1, true);
        let th = crate::theme::builtin("github-light").unwrap();
        let area = Area { col: 0, row: 3, cols: 20, rows: 10 };
        let first = p.aim(k.clone(), 34);
        p.want(vec![first.clone()], (2.0, th, true, false), &mut String::new(), Instant::now());
        arrive(&mut p, &events, &k);
        p.place(Some(&first), 34, area, &mut String::new());
        // A held key runs ahead: each part lands a little short of the screen, and still shows.
        let next = p.aim(k.clone(), 680);
        p.want(vec![next.clone()], (2.0, th, true, false), &mut String::new(), Instant::now());
        arrive(&mut p, &events, &k);
        let at = next.top + next.span - 170 + 51;
        p.place(Some(&p.aim(k.clone(), at)), at, area, &mut String::new());
        assert_eq!((p.shown(), p.top), (Some(&next), next.top + next.span - 170));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_scroll_draws_at_once_without_waiting_for_rest() {
        let (wake, _events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 300 << 20, 1, true);
        let th = crate::theme::builtin("github-light").unwrap();
        let k = key("/nonexistent/a.md");
        let t0 = Instant::now();
        p.want(vec![k.clone()], (2.0, th, true, false), &mut String::new(), t0);
        let aimed = p.aim(k, 34);
        p.want(vec![aimed], (2.0, th, true, false), &mut String::new(), t0 + Duration::from_millis(30));
        assert!(p.shared.q.lock().unwrap().rest_until.is_none());
    }

    #[test]
    fn the_scroll_reaches_the_end_of_a_short_file() {
        let (dir, k) = long_file("end", 4);
        let (wake, events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 300 << 20, 1, true);
        let th = crate::theme::builtin("github-light").unwrap();
        let aimed = p.aim(k.clone(), 170);
        p.want(vec![aimed.clone()], (2.0, th, true, false), &mut String::new(), Instant::now());
        arrive(&mut p, &events, &k);
        let e = &p.held[0];
        let end = e.end.unwrap();
        assert!(end > 170 && e.from + e.drawn == end, "{} {} {end}", e.from, e.drawn);
        assert_eq!(p.reach(&k, 0), Some((end - 170, true)));
        p.place(Some(&aimed), 10_000, Area { col: 0, row: 3, cols: 20, rows: 10 }, &mut String::new());
        assert_eq!(p.top, end - 170, "the screen stops at the end");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_last_file_keeps_its_screen_and_a_far_part_is_not_shown_as_the_top() {
        let (dir, k) = long_file("keeps", 400);
        let b = Key { path: dir.join("b.md"), ..k };
        let (wake, events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 300 << 20, 1, true);
        let th = crate::theme::builtin("github-light").unwrap();
        let area = Area { col: 0, row: 3, cols: 20, rows: 10 };
        let aimed = p.aim(k.clone(), 340);
        p.want(vec![aimed.clone()], (2.0, th, true, false), &mut String::new(), Instant::now());
        arrive(&mut p, &events, &k);
        p.place(Some(&aimed), 340, area, &mut String::new());
        assert_eq!(p.top, 340);
        // b.md isn't drawn yet: a.md stays at the screen it showed.
        let mut out = String::new();
        p.place(Some(&b), 0, area, &mut out);
        assert!(out.contains(&format!("y={},", 340 - aimed.top)) && p.top == 340, "{out}");
        // Back on a.md at its top, the part further down isn't shown as its top.
        let mut out = String::new();
        p.place(Some(&k), 0, area, &mut out);
        assert!(p.shown().is_none() && !out.contains("a=p,") && out.contains("a=d,d=i,"), "{out}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_window_of_the_selected_file_counts_as_its_preview() {
        let (dir, k) = long_file("counts", 400);
        let (wake, events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 300 << 20, 1, true);
        let th = crate::theme::builtin("github-light").unwrap();
        let aimed = p.aim(k.clone(), 34);
        p.want(vec![aimed.clone()], (2.0, th, true, false), &mut String::new(), Instant::now());
        arrive(&mut p, &events, &k);
        assert!(p.holds(&aimed));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A long-paragraph file that a new width wraps again, placed `at` px down, and the source line at its top.
    fn scrolled(tag: &str, at: u32) -> (PathBuf, Preview, Receiver<Event>, Key, u32) {
        let dir = std::env::temp_dir().join(format!("mddog-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("wrap.md");
        let words = "word ".repeat(40);
        std::fs::write(&f, (0..60).map(|i| format!("para {i} {words}\n\n")).collect::<String>()).unwrap();
        let k = Key { path: f, ..key("") };
        let (wake, events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 300 << 20, 1, true);
        let th = crate::theme::builtin("github-light").unwrap();
        let aimed = p.aim(k.clone(), at);
        p.want(vec![aimed.clone()], (2.0, th, true, false), &mut String::new(), Instant::now());
        arrive(&mut p, &events, &k);
        p.place(Some(&aimed), at, Area { col: 0, row: 3, cols: 20, rows: 10 }, &mut String::new());
        let line = position::capture(&p.held[0].blocks, f64::from(at) / 2.0).unwrap().line;
        (dir, p, events, k, line)
    }

    fn redraw(p: &mut Preview, events: &Receiver<Event>, k: &Key, at: u32) {
        let th = crate::theme::builtin("github-light").unwrap();
        let aimed = p.aim(k.clone(), at);
        p.want(vec![aimed], (2.0, th, true, false), &mut String::new(), Instant::now());
        arrive(p, events, k);
    }

    fn line_at(p: &Preview, k: &Key, px: u32) -> u32 {
        let e = p.held.iter().find(|e| e.key.same_file(k)).unwrap();
        position::capture(&e.blocks, f64::from(px) / 2.0).unwrap().line
    }

    #[test]
    fn a_new_width_keeps_the_same_text_at_the_top() {
        let (dir, mut p, events, k, line) = scrolled("anchor", 1700);
        let k2 = Key { width: 240, ..k };
        assert_eq!(p.follow(&k2, 2.0, 100), Some(1700));
        redraw(&mut p, &events, &k2, 1700);
        let px = p.follow(&k2, 2.0, 100).unwrap();
        assert_ne!(px, 1700, "the text wrapped again");
        assert_eq!(line_at(&p, &k2, px), line);
        assert!(p.kept.is_none() && p.follow(&k2, 2.0, px / 17).is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_scroll_while_the_new_size_draws_drops_the_anchor() {
        let (dir, mut p, events, k, _) = scrolled("anchorscroll", 1700);
        let k2 = Key { width: 240, ..k };
        p.follow(&k2, 2.0, 100);
        redraw(&mut p, &events, &k2, 1700);
        assert_eq!(p.follow(&k2, 2.0, 103), None);
        assert!(p.kept.is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_second_font_change_before_the_draw_still_finds_the_text() {
        let (dir, mut p, events, k, line) = scrolled("anchortwice", 1700);
        let k2 = Key { width: 240, ..k.clone() };
        p.follow(&k2, 2.0, 100);
        let k3 = Key { width: 300, ..k };
        assert_eq!(p.follow(&k3, 2.0, 100), None, "still waiting for the draw");
        redraw(&mut p, &events, &k3, 1700);
        let px = p.follow(&k3, 2.0, 100).unwrap();
        assert_eq!(line_at(&p, &k3, px), line);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn another_file_or_a_save_drops_the_anchor() {
        let (dir, mut p, _events, k, _) = scrolled("anchorother", 1700);
        let k2 = Key { width: 240, ..k };
        let saved = Key { mtime: SystemTime::UNIX_EPOCH + Duration::from_secs(1), ..k2.clone() };
        assert_eq!(p.follow(&saved, 2.0, 100), None);
        p.follow(&k2, 2.0, 100);
        assert_eq!(p.follow(&Key { path: dir.join("other.md"), ..k2 }, 2.0, 100), None);
        assert!(p.kept.is_none());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn text_that_wraps_past_the_lines_drawn_is_looked_for_further_down() {
        let dir = std::env::temp_dir().join(format!("mddog-anchorfar-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("far.md");
        // Short paragraphs between many blank lines: few pixels per source line, until a narrow width wraps them.
        let words = "word ".repeat(12);
        std::fs::write(&f, (0..80).map(|i| format!("para {i} {words}\n{}", "\n".repeat(9))).collect::<String>()).unwrap();
        let k = Key { path: f, width: 1600, ..key("") };
        let (wake, events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 300 << 20, 1, true);
        let th = crate::theme::builtin("github-light").unwrap();
        let aimed = p.aim(k.clone(), 1700);
        p.want(vec![aimed.clone()], (2.0, th, true, false), &mut String::new(), Instant::now());
        arrive(&mut p, &events, &k);
        p.place(Some(&aimed), 1700, Area { col: 0, row: 3, cols: 80, rows: 10 }, &mut String::new());
        let line = position::capture(&p.held[0].blocks, 850.0).unwrap().line;
        let k2 = Key { width: 160, ..k };
        assert_eq!(p.follow(&k2, 2.0, 100), Some(1700));
        redraw(&mut p, &events, &k2, 1700);
        let further = p.follow(&k2, 2.0, 100).unwrap();
        assert!(further > 1700 && p.kept.is_some(), "{further}");
        redraw(&mut p, &events, &k2, further / 17 * 17);
        let mut px = p.follow(&k2, 2.0, further / 17).unwrap();
        // Each look goes further, until the text is drawn.
        while p.kept.is_some() {
            redraw(&mut p, &events, &k2, px / 17 * 17);
            px = p.follow(&k2, 2.0, px / 17).unwrap();
        }
        let e = p.held.iter().rev().find(|e| e.key.same_file(&k2)).unwrap();
        assert_eq!(position::capture(&e.blocks, f64::from(px) / 2.0).unwrap().line, line);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_top_of_a_file_needs_no_anchor() {
        let (dir, mut p, _events, k, _) = scrolled("anchortop", 0);
        assert_eq!(p.follow(&Key { width: 240, ..k }, 2.0, 0), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_failure_is_tried_again_after_the_selection_moves_away() {
        let (dir, keys) = files("retry", 2);
        let missing = Key { path: dir.join("later.md"), ..keys[0].clone() };
        let (wake, events) = mpsc::channel();
        let mut p = Preview::new(wake, Medium::Shm, 300 << 20, 1, true);
        let th = crate::theme::builtin("github-light").unwrap();
        p.want(vec![missing.clone()], (2.0, th, true, false), &mut String::new(), Instant::now());
        settle(&p, &events);
        p.receive(Some(&missing), &mut vec![], &mut String::new());
        assert!(p.failed(&missing));
        std::fs::write(&missing.path, "# Now here\n").unwrap();
        p.want(vec![keys[1].clone()], (2.0, th, true, false), &mut String::new(), Instant::now() + REST);
        p.want(vec![missing.clone()], (2.0, th, true, false), &mut String::new(), Instant::now() + REST * 2);
        settle(&p, &events);
        p.receive(Some(&missing), &mut vec![], &mut String::new());
        assert!(!p.failed(&missing) && p.holds(&missing));
        std::fs::remove_dir_all(&dir).ok();
    }
}
