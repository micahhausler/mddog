//! The engine: lays out and draws the page with CoreText and CoreGraphics, and answers the viewer's
//! calls (search, selection, hit tests, wide-block scrolling) from the laid-out `Page`.
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::DerefMut;
use std::path::Path;

use crate::render::bidi;
use crate::render::doc::{self, Doc};
use crate::render::images::Images;
use crate::render::layout::{self, Opts, place_bar};
use crate::render::page::{BtnKind, HScroll, Kind, NO_TEXT, Page};
use crate::render::raster::{self, Ctx, Expanded, Label, Overlay};
use crate::render::svg::render_view;
use crate::render::text::Fonts;
use crate::render::theme::Theme;

/// A block of the page: its source lines and where it sits, in CSS pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Block {
    pub start: u32,
    pub end: u32,
    pub top: f64,
    pub height: f64,
}

/// How the page is laid out. Widths are in CSS pixels, and `scale` is device pixels per CSS pixel.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    pub width: f64,
    pub max_width: f64,
    pub scale: f64,
    /// Long code lines wrap in place of scrolling sideways.
    pub wrap: bool,
    /// Source line numbers show left of the text.
    pub gutter: bool,
    /// How many source lines come before line 1, as a code file's added fence does.
    pub line_shift: u32,
}

/// `[x, y, w, h]` in CSS pixels.
pub type Rect = [f64; 4];

/// The laid-out page: its source blocks, their text, the headings and the height, in CSS pixels.
#[derive(Default)]
pub struct Layout {
    pub blocks: Vec<Block>,
    pub texts: Vec<String>,
    pub headings: Vec<(u8, String, f64)>,
    pub height: f64,
    /// Each numbered row: its 1-based source line and its baseline.
    pub numbers: Vec<(u32, f64)>,
}

#[derive(Debug, PartialEq)]
pub enum Press {
    Nothing,
    Copy {
        text: String,
        rects: Vec<Rect>,
        label: String,
    },
    /// Opens Mermaid diagram `i` over the view.
    Expand(usize),
    /// Something on the page changed in place: draw these boxes again.
    Redraw(Vec<Rect>),
    /// The page changed, so lay it out again.
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pointer {
    Default,
    Text,
    Hand,
}

/// A selection change, in CSS pixels.
#[derive(Clone, Copy, Debug)]
pub enum Select {
    /// From the anchor point to the focus point.
    Range(f64, f64, f64, f64),
    Word(f64, f64),
    Clear,
}

/// RGBA pixels of part of the page, in a buffer the caller chose.
pub struct Snapshot<B> {
    pub width: usize,
    pub height: usize,
    pub rgba: B,
}

pub struct Engine {
    frame: Cell<Frame>,
    smooth: bool,
    display_p3: Cell<bool>,
    offline: Cell<bool>,
    still: Cell<bool>,
    st: RefCell<State>,
}

struct State {
    fonts: Fonts,
    th: Theme,
    doc: Option<Doc>,
    images: Images,
    toggled: HashSet<usize>,
    /// Zoomed diagrams, by index.
    views: HashMap<usize, View>,
    /// The diagram a drag pans, and the pointer's last spot (device px).
    pan: Option<(usize, f32, f32)>,
    page: Page,
    runs: Vec<(usize, usize, u32)>,
    ov: Overlay,
    sel: Option<(usize, usize)>,
    matches: Vec<(usize, usize)>,
    cur: Option<usize>,
    held: Option<usize>,
    /// How far right of the held thumb's center the press was, so a drag keeps the thumb under the pointer.
    grip: f32,
}

/// A zoomed diagram's view: `z` device pixels per SVG unit, with SVG point (`x`, `y`) at the frame's top left.
/// `fit` is the fit size it zoomed from, so a layout that changes it drops the view.
#[derive(Clone, Copy, Debug)]
struct View {
    fit: f32,
    z: f32,
    x: f32,
    y: f32,
}

/// Each click zooms by 1.25 twice.
const ZOOM_STEP: f32 = 1.5625;

/// The offset rule along one axis: a view wider than the content keeps all of it in sight, and a narrower
/// one stays within it.
fn clamp_view(o: f32, view: f32, content: f32) -> f32 {
    if view >= content { o.clamp(content - view, 0.0) } else { o.clamp(0.0, content - view) }
}

impl Engine {
    /// `smooth` turns font smoothing on for every snapshot.
    pub fn new(width: f64, scale: f64, smooth: bool) -> Engine {
        let st = State {
            fonts: Fonts::new(),
            th: Theme::new(crate::theme::builtin("github-light").unwrap_or_else(|| unreachable!())),
            doc: None,
            images: Images::new(".".into()),
            toggled: HashSet::new(),
            views: HashMap::new(),
            pan: None,
            page: Page::default(),
            runs: vec![],
            ov: Overlay::default(),
            sel: None,
            matches: vec![],
            cur: None,
            held: None,
            grip: 0.0,
        };
        Engine {
            frame: Cell::new(Frame { width, max_width: f64::INFINITY, scale, wrap: false, gutter: false, line_shift: 0 }),
            smooth,
            display_p3: Cell::new(false),
            offline: Cell::new(false),
            still: Cell::new(false),
            st: RefCell::new(st),
        }
    }

    pub fn load(&self, src: &str, base: &Path, frame: Frame, th: &crate::theme::Theme, callouts: doc::Callouts) {
        self.frame.set(frame);
        let mut st = self.st.borrow_mut();
        crate::trace::mark("parse start");
        st.th = Theme::new(th);
        let (body, code) = (st.th.font_body.clone(), st.th.font_code.clone());
        st.fonts.set_families(body, code);
        st.doc = Some(doc::parse_for(if src.trim().is_empty() { "*This file is empty.*" } else { src }, callouts, th.dark));
        crate::trace::mark("parsed");
        st.images = Images::new(base.to_path_buf());
        st.images.offline = self.offline.get();
        // A preview loads without anyone asking, so an offline engine skips huge local images.
        st.images.max_local = self.offline.get().then_some(16 << 20);
        st.images.budget = self.offline.get().then_some(256 << 20);
        st.images.dark = th.dark;
        let State { doc, images, th, .. } = &mut *st;
        if let Some(doc) = doc {
            let mut srcs = vec![];
            crate::render::images::sources(&doc.blocks, &mut srcs);
            // The local images decode and the diagrams build while the code highlights.
            crate::render::highlight::prefetch(doc, || {
                images.prefetch(srcs);
                crate::trace::mark("local images decoded");
                crate::render::mermaid::prefetch(&doc.blocks, th);
                crate::trace::mark("diagrams built");
            });
            crate::trace::mark("code highlighted");
        }
        st.toggled.clear();
        st.views.clear();
        st.sel = None;
        st.held = None;
        st.ov = Overlay::default();
        self.relayout(&mut st);
        crate::trace::mark("laid out");
    }

    fn relayout(&self, st: &mut State) {
        self.relayout_at(st, 1.0);
    }

    fn relayout_at(&self, st: &mut State, ratio: f32) {
        let Some(doc) = st.doc.take() else { return };
        let f = self.frame.get();
        let o = Opts {
            width: (f.width * f.scale) as f32,
            scale: f.scale as f32,
            max_width: (f.max_width * f.scale) as f32,
            wrap_code: f.wrap,
            toggled: st.toggled.clone(),
            gutter: f.gutter,
            line_shift: f.line_shift,
        };
        let before = st.page.diagrams.len();
        let scrolled: Vec<f32> = st.ov.hoff.iter().zip(&st.page.hscroll).map(|(o, h)| (o - h.start) * ratio).collect();
        let State { fonts, th, images, .. } = st;
        fonts.set_scale(o.scale);
        st.page = layout::layout(fonts, th, &o, &doc, images);
        st.doc = Some(doc);
        // Each layout fetches the remote images it saw first, such as those in a <details> just opened.
        let wanted = std::mem::take(&mut st.page.wanted);
        st.images.fetch(wanted);
        st.runs = build_runs(&st.page);
        // Offsets are kept by index, so a layout that adds or drops a wide block starts them all over.
        let kept = scrolled.len() == st.page.hscroll.len();
        st.ov.hoff = st.page.hscroll.iter().enumerate().map(|(i, h)| if kept { (h.start + scrolled[i]).clamp(0.0, h.max) } else { h.start }).collect();
        st.sel = None;
        st.ov.expanded = None;
        // Button and scroll-bar indices point into the old page.
        st.ov.hover_btn = None;
        st.ov.copied_btn = None;
        st.held = None;
        st.pan = None;
        // Views are kept by index, so a layout that adds or drops a diagram (a <details> toggle) drops them all.
        let n = st.page.diagrams.len();
        let views = std::mem::take(&mut st.views);
        for (i, v) in views.into_iter().filter(|_| n == before) {
            if st.page.diagrams.get(i).is_some_and(|d| d.zoom.is_some() && (d.fit - v.fit).abs() < 1e-4) {
                st.views.insert(i, v);
                self.show(st, i);
            }
        }
        if !st.matches.is_empty() {
            st.matches.clear();
            st.cur = None;
        }
    }

    /// Waits up to `timeout` for the remote images, then lays out again if any arrived.
    pub fn wait_images(&self, timeout: std::time::Duration) {
        let end = std::time::Instant::now() + timeout;
        let mut st = self.st.borrow_mut();
        let mut changed = false;
        while st.images.loading() > 0 && std::time::Instant::now() < end {
            std::thread::sleep(std::time::Duration::from_millis(10));
            changed |= st.images.poll();
        }
        if changed {
            self.relayout(&mut st);
        }
    }

    /// Draws snapshots in Display P3 rather than sRGB, for a terminal that shows image pixels as Display P3.
    pub fn set_display_p3(&self, on: bool) {
        self.display_p3.set(on);
    }

    /// Remote images in later loads come only from the cache. A miss shows the alt text.
    pub fn set_offline(&self, on: bool) {
        self.offline.set(on);
    }

    pub fn set_still(&self, on: bool) {
        self.still.set(on);
    }

    pub fn frame(&self) -> Frame {
        self.frame.get()
    }

    /// Lays the loaded page out again, unless `frame` is the one it already has.
    pub fn lay_out(&self, frame: Frame) {
        let old = self.frame.replace(frame);
        if old != frame {
            // Sideways offsets are in layout pixels, so they scale with the page to stay on the same text.
            self.relayout_at(&mut self.st.borrow_mut(), (frame.scale / old.scale) as f32);
        }
    }

    fn scale(&self) -> f64 {
        self.frame.get().scale
    }

    /// Draws `h` CSS pixels of the page from `y`, at `scale`, into a buffer of the size `alloc` is asked for.
    pub fn snapshot<B: DerefMut<Target = [u8]>>(&self, y: f64, h: f64, scale: f64, alloc: impl FnOnce(usize) -> Option<B>) -> Option<Snapshot<B>> {
        let (width, height) = ((self.frame.get().width * scale).round() as usize, (h * scale).round() as usize);
        let mut rgba = alloc(width * height * 4)?;
        let dst = rgba.get_mut(..width * height * 4)?;
        let mut st = self.st.borrow_mut();
        let s = self.scale() as f32;
        let (top, bottom) = (y as f32 * s, (y + h) as f32 * s);
        let page = &st.page;
        // Some fonts draw outside the line's box: stacked accents above it, and tall math or Urdu below.
        let near = |it: &crate::render::page::Item| it.y - it.h / 2.0 <= bottom && it.y + it.h * 1.5 >= top;
        let items: Vec<u32> = page.items.iter().enumerate().filter(|(_, it)| near(it)).map(|(i, _)| i as u32).collect();
        overlay(&mut st, top, bottom, &items);
        let State { fonts, page, th, ov, .. } = &mut *st;
        let cx = Ctx { page, th, scale: s, ov, smooth: self.smooth, display_p3: self.display_p3.get(), buttons: !self.still.get() };
        raster::render_into(fonts, &cx, top, height, width, &items, scale / self.scale(), dst);
        Some(Snapshot { width, height, rgba })
    }

    fn css(&self, r: (f32, f32, f32, f32)) -> Rect {
        let s = self.scale();
        [f64::from(r.0) / s, f64::from(r.1) / s, f64::from(r.2) / s, f64::from(r.3) / s]
    }

    fn rects_of(&self, st: &mut State, a: usize, b: usize) -> Vec<Rect> {
        match_rects(st, a, b).into_iter().map(|r| self.css((r.0 + dx(st, r.4), r.1, r.2, r.3))).collect()
    }

    fn sel_rects(&self) -> Vec<Rect> {
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        st.sel.map(|(a, b)| self.rects_of(st, a, b)).unwrap_or_default()
    }

    /// Shows diagram `i` over the view from CSS `top`, `height` tall, drawn again to fill it as GitHub's
    /// expanded view does: 16 px padding, the full width, centered. A zoomed diagram shows the part in its frame.
    /// Returns the old box and the new one.
    pub fn expand(&self, i: usize, top: f64, height: f64) -> Vec<Rect> {
        let mut out = self.collapse();
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        let Some(d) = st.page.diagrams.get(i) else { return out };
        let s = self.scale() as f32;
        let y = top as f32 * s;
        let h = (height as f32 * s).min(st.page.h - y).max(0.0);
        let pad = 16.0 * s;
        let (aw, ah) = (st.page.w - 2.0 * pad, h - 2.0 * pad);
        let size = d.tree.size();
        let (x0, y0, w1, h1) = match (st.views.get(&i), &d.zoom) {
            (Some(v), Some(zb)) => (v.x, v.y, zb.frame.2 / v.z, zb.frame.3 / v.z),
            _ => (0.0, 0.0, size.width(), size.height()),
        };
        let z = (aw / w1).min(ah / h1).max(0.01);
        let Some(bmp) = render_view(&d.tree, (w1 * z).round() as u32, (h1 * z).round() as u32, z, x0, y0) else { return out };
        let (bw, bh) = (bmp.w as f32, bmp.h as f32);
        st.ov.expanded = Some(Expanded { y, h, x: (st.page.w - bw) / 2.0, top: y + (h - bh) / 2.0, bmp: std::rc::Rc::new(bmp) });
        out.push(self.css((0.0, y, st.page.w, h)));
        out
    }

    /// Draws diagram `i` at its view, or at the fit size without one, and places its zoom bar. Returns its frame.
    fn show(&self, st: &mut State, i: usize) -> Option<Rect> {
        let d = st.page.diagrams.get(i)?;
        let zb = d.zoom.as_ref()?;
        let frame = zb.frame;
        let max = d.max_zoom(zb.scale);
        let view = st.views.get(&i).copied();
        let (rect, bmp) = match view {
            Some(v) => (frame, std::rc::Rc::new(render_view(&d.tree, frame.2.round() as u32, frame.3.round() as u32, v.z, v.x, v.y)?)),
            None => (d.rect, d.bmp.clone()),
        };
        let it = &mut st.page.items[d.item];
        (it.x, it.y, it.w, it.h) = rect;
        it.k = Kind::Img(bmp);
        place_bar(&mut st.page, i, view.map(|v| (v.z, max)));
        Some(self.css(frame))
    }

    /// Zooms diagram `i` to `z` device pixels per SVG unit, from the fit size, where the view goes,
    /// to three CSS pixels per unit.
    fn zoom_to(&self, st: &mut State, i: usize, z: f32) -> Option<Rect> {
        let d = st.page.diagrams.get(i)?;
        let frame = d.zoom.as_ref()?.frame;
        let (fit, size) = (d.fit, d.tree.size());
        let z = z.min(d.max_zoom(self.scale() as f32));
        if z <= fit * 1.001 {
            st.views.remove(&i);
            return self.show(st, i);
        }
        let old = st.views.get(&i).copied().unwrap_or(View { fit, z: fit, x: 0.0, y: 0.0 });
        // A zoom from the fit size keeps the diagram's top center in place, so a short, wide diagram keeps its top
        // row in view (zooming on its center would cut the top off). A later zoom keeps the frame's center.
        let (ax, ay) = if st.views.contains_key(&i) { (frame.2 / 2.0, frame.3 / 2.0) } else { (d.rect.2 / 2.0, 0.0) };
        let (cx, cy) = (old.x + ax / old.z, old.y + ay / old.z);
        let x = clamp_view(cx - ax / z, frame.2 / z, size.width());
        let y = clamp_view(cy - ay / z, frame.3 / z, size.height());
        st.views.insert(i, View { fit, z, x, y });
        self.show(st, i)
    }

    /// Moves zoomed diagram `i` by device pixels, as a drag does. Returns its frame when it moved.
    fn pan_by(&self, st: &mut State, i: usize, dx: f32, dy: f32) -> Option<Rect> {
        let (d, v) = (st.page.diagrams.get(i)?, st.views.get(&i).copied()?);
        let (zb, size) = (d.zoom.as_ref()?, d.tree.size());
        let x = clamp_view(v.x - dx / v.z, zb.frame.2 / v.z, size.width());
        let y = clamp_view(v.y - dy / v.z, zb.frame.3 / v.z, size.height());
        if (x - v.x).abs() < 1e-3 && (y - v.y).abs() < 1e-3 {
            return None;
        }
        st.views.insert(i, View { x, y, ..v });
        self.show(st, i)
    }

    /// The zoomed diagram whose frame holds the point, off its buttons.
    fn zoomed_at(st: &State, x: f32, y: f32) -> Option<usize> {
        if st.page.buttons.iter().any(|b| b.hit(x, y)) {
            return None;
        }
        st.views.keys().copied().find(|&i| {
            st.page.diagrams[i].zoom.as_ref().is_some_and(|z| {
                let f = z.frame;
                x >= f.0 && x <= f.0 + f.2 && y >= f.1 && y <= f.1 + f.3
            })
        })
    }

    /// Closes the expanded diagram. Returns the box it covered.
    pub fn collapse(&self) -> Vec<Rect> {
        let mut st = self.st.borrow_mut();
        let Some(e) = st.ov.expanded.take() else { return vec![] };
        vec![self.css((0.0, e.y, st.page.w, e.h))]
    }

    #[cfg(debug_assertions)]
    pub fn expanded(&self) -> bool {
        self.st.borrow().ov.expanded.is_some()
    }

    /// The full rows a button is on: its label is drawn beside it.
    fn btn_rect(&self, st: &State, b: usize) -> Rect {
        let s = self.scale() as f32;
        let b = &st.page.buttons[b];
        self.css((0.0, b.y - 4.0 * s, st.page.w, b.h + 8.0 * s))
    }

    fn px(&self, v: f64) -> f32 {
        (v * self.scale()) as f32
    }

    pub fn layout(&self) -> Layout {
        let st = self.st.borrow();
        let p = &st.page;
        let s = self.scale();
        Layout {
            blocks: p.blocks.iter().map(|b| Block { start: b.start, end: b.end, top: f64::from(b.top) / s, height: f64::from(b.h) / s }).collect(),
            texts: p.blocks.iter().map(|b| p.text_str(b.tx.0, b.tx.1.min(b.tx.0 + 200))).collect(),
            headings: p.heads.iter().map(|h| (h.level, h.text.clone(), f64::from(h.y) / s)).collect(),
            height: f64::from(p.h) / s,
            numbers: p.numbers.iter().map(|row| (row.line, f64::from(row.baseline) / s)).collect(),
        }
    }

    /// The 1-based source line at `y` CSS pixels.
    pub fn source_line(&self, y: f64) -> Option<u32> {
        let st = self.st.borrow();
        let page = &st.page;
        let y = self.px(y);
        let block = page.blocks.iter().find(|b| b.start > 0 && y < b.top + b.h);
        let last = page.blocks.iter().rfind(|b| b.start > 0);
        // Footnote rows follow the last mapped block.
        let (top, bottom) = block.map_or_else(|| (last.map_or(0.0, |b| b.top + b.h), f32::INFINITY), |b| (b.top, b.top + b.h));
        let rows = page.numbers.iter().filter(|row| row.top >= top && row.top < bottom);
        rows.clone()
            .filter(|row| row.top <= y)
            .max_by(|a, b| a.top.total_cmp(&b.top))
            .or_else(|| rows.min_by(|a, b| a.top.total_cmp(&b.top)))
            .map(|row| row.line)
            .or_else(|| block.map(|b| b.start))
            .or_else(|| {
                let b = last?;
                Some(page.numbers.iter().filter(|row| row.top >= b.top).max_by(|a, b| a.top.total_cmp(&b.top)).map_or(b.start, |row| row.line))
            })
    }

    pub fn search(&self, q: &str, keep: Option<usize>) -> Vec<Vec<Rect>> {
        self.find(q, keep);
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        st.matches.clone().into_iter().map(|(a, b)| self.rects_of(st, a, b)).collect()
    }

    /// Returns each match's top and height.
    pub fn find(&self, q: &str, keep: Option<usize>) -> Vec<(f64, f64)> {
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        st.matches = find_all(&st.page.text, q);
        st.cur = (!st.matches.is_empty()).then_some(keep.filter(|&k| k < st.matches.len()).unwrap_or(0));
        let s = self.scale();
        st.matches.iter().filter_map(|&(a, b)| extent(st, a, b)).map(|(top, bottom)| (f64::from(top) / s, f64::from(bottom - top) / s)).collect()
    }

    pub fn search_current(&self, i: usize) -> Vec<Rect> {
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        let mut out = st.cur.and_then(|c| st.matches.get(c).copied()).map(|(a, b)| self.rects_of(st, a, b)).unwrap_or_default();
        st.cur = Some(i);
        out.extend(self.reveal(st, i));
        out.extend(st.cur.and_then(|c| st.matches.get(c).copied()).map(|(a, b)| self.rects_of(st, a, b)).unwrap_or_default());
        out
    }

    /// Scrolls the wide block that holds match `i` sideways until the match shows. Returns the block's rect
    /// when it moved.
    fn reveal(&self, st: &mut State, i: usize) -> Option<Rect> {
        let (a, b) = st.matches.get(i).copied()?;
        let r = match_rects(st, a, b).into_iter().next()?;
        let k = usize::from(r.4).checked_sub(1)?;
        let (hs, off) = (&st.page.hscroll[k], st.ov.hoff[k]);
        let pad = 16.0 * self.scale() as f32;
        let (x0, x1) = (r.0 - hs.x, r.0 + r.2 - hs.x);
        let want = if x0 < off {
            x0 - pad
        } else if x1 > off + hs.w {
            x1 - hs.w + pad
        } else {
            return None;
        };
        self.shift(st, k, want - off).then(|| self.region(st, k))
    }

    pub fn search_clear(&self) {
        let mut st = self.st.borrow_mut();
        st.matches.clear();
        st.cur = None;
    }

    pub fn hover(&self, x: f64, y: f64) -> (Pointer, Vec<Rect>) {
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        let (x, y) = (self.px(x), self.px(y));
        let shape = pointer(st, x, y);
        let hb = st.page.buttons.iter().position(|b| b.hit(x, y));
        let mut rects = vec![];
        if hb != st.ov.hover_btn {
            for b in [st.ov.hover_btn, hb].into_iter().flatten() {
                rects.push(self.btn_rect(st, b));
            }
            st.ov.hover_btn = hb;
        }
        (shape, rects)
    }

    pub fn link(&self, x: f64, y: f64) -> Option<String> {
        let st = self.st.borrow();
        let l = link_at(&st, self.px(x), self.px(y))?;
        Some(st.page.urls.get(l as usize - 1).cloned().unwrap_or_default())
    }

    /// Each link box in view, cut to the view and to its scrolled block, with the link's index and URL.
    pub fn link_boxes(&self, top: f64, height: f64) -> Vec<(Rect, u32, String)> {
        let st = self.st.borrow();
        let (top, bottom) = (self.px(top), self.px(top + height));
        st.page
            .links
            .iter()
            .filter_map(|l| {
                let r = shown_part(&st, (l.x + dx(&st, l.clip), l.y, l.w, l.h), l.clip, top, bottom)?;
                Some((self.css(r), l.link, st.page.urls.get(l.link as usize - 1).cloned().unwrap_or_default()))
            })
            .collect()
    }

    pub fn targets(&self, top: f64, height: f64) -> Vec<Rect> {
        let st = self.st.borrow();
        let (top, bottom) = (self.px(top), self.px(top + height));
        let visible = |r, clip| shown_part(&st, r, clip, top, bottom);
        let mut best: HashMap<u32, (f32, f32, f32, f32)> = HashMap::new();
        for l in &st.page.links {
            if let Some(r) = visible((l.x + dx(&st, l.clip), l.y, l.w, l.h), l.clip) {
                let e = best.entry(l.link).or_insert(r);
                if r.3 > e.3 + self.scale() as f32 {
                    *e = r;
                }
            }
        }
        let mut out: Vec<(f32, f32, f32, f32)> = best.into_values().collect();
        out.extend(st.page.buttons.iter().filter(|b| b.w > 0.0 && !b.off).filter_map(|b| visible((b.x, b.y, b.w, b.h), 0)));
        let marker = 12.0 * self.scale() as f32;
        out.extend(st.page.toggles.iter().filter_map(|t| visible((t.0, t.1, t.2.min(marker), t.3), 0)));
        out.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.total_cmp(&b.0)));
        out.into_iter().map(|r| self.css(r)).collect()
    }

    pub fn set_labels(&self, labels: &[(Rect, String, usize)], top: f64, height: f64) -> Vec<Rect> {
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        let s = self.scale() as f32;
        let f = Label::font(s);
        let (a, d) = st.fonts.ascent_descent(f);
        let mut out: Vec<Rect> = st.ov.labels.iter().map(|l| self.css(l.bounds(s))).collect();
        st.ov.labels = labels
            .iter()
            .map(|(r, text, typed)| {
                let w = st.fonts.measure(f, &text.to_ascii_uppercase()) + 8.0 * s;
                let x = self.px(r[0]).min(st.page.w - w).max(0.0);
                let h = a + d + 3.0 * s;
                let y = self.px(r[1]).min(self.px(r[1] + r[3]) - h).min(self.px(top + height) - h).max(self.px(top)).max(0.0);
                Label { x, y, w, h, text: text.clone(), typed: *typed }
            })
            .collect();
        out.extend(st.ov.labels.iter().map(|l| self.css(l.bounds(s))));
        out
    }

    pub fn reset_copy(&self) -> Vec<Rect> {
        let mut st = self.st.borrow_mut();
        let Some(b) = st.ov.copied_btn.take() else { return vec![] };
        vec![self.btn_rect(&st, b)]
    }

    /// Like a browser, looks for `id` as the link spells it, then with `%XX` decoded.
    pub fn anchor_y(&self, id: &str) -> Option<f64> {
        let st = self.st.borrow();
        let find = |id: &str| st.page.anchors.get(id).copied();
        let raw = id.to_lowercase();
        let y = find(&raw).or_else(|| {
            let id = crate::render::media::percent_decode(id).map_or(raw, |id| id.to_lowercase());
            find(&id).or_else(|| find(&doc::slug(&id)))
        })?;
        Some(f64::from(y) / self.scale()).filter(|y| *y >= 0.0)
    }

    pub fn code_line_y(&self, block: usize, line: u32) -> Option<f64> {
        let st = self.st.borrow();
        let tops = st.page.code_lines.get(block)?;
        let i = (line.max(1) as usize - 1).min(tops.len().checked_sub(1)?);
        Some(f64::from(tops[i]) / self.scale())
    }

    /// Changes the selection. Returns how many rects the old selection had, then its rects and the new one's.
    pub fn select(&self, sel: Select) -> (usize, Vec<Rect>) {
        let mut out = self.sel_rects();
        let n = out.len();
        self.reselect(sel);
        out.extend(self.sel_rects());
        (n, out)
    }

    /// Returns only the rows that changed.
    pub fn reselect(&self, sel: Select) -> Vec<Rect> {
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        let old = st.sel;
        st.sel = match sel {
            Select::Range(ax, ay, fx, fy) => {
                let (p, q) = (hit_char(st, self.px(ax), self.px(ay)), hit_char(st, self.px(fx), self.px(fy)));
                p.zip(q).map(|(p, q)| dragged(&p, &q))
            }
            Select::Word(x, y) => hit_char(st, self.px(x), self.px(y)).map(|h| word_at(&st.page.text, h.at)),
            Select::Clear => None,
        };
        let changed = match (old, st.sel) {
            (Some((a, b)), Some((c, d))) if a.max(c) < b.min(d) => vec![(a.min(c), a.max(c)), (b.min(d), b.max(d))],
            (old, new) => old.into_iter().chain(new).collect(),
        };
        let w = st.page.w;
        changed.into_iter().filter(|(a, b)| a < b).filter_map(|(a, b)| extent(st, a, b)).map(|(top, bottom)| self.css((0.0, top, w, bottom - top))).collect()
    }

    pub fn selection_text(&self) -> String {
        let st = self.st.borrow();
        st.sel.map(|(a, b)| st.page.text_str(a, b)).unwrap_or_default()
    }

    pub fn has_selection(&self) -> bool {
        self.st.borrow().sel.is_some_and(|(a, b)| a < b)
    }

    pub fn pending_images(&self) -> usize {
        self.st.borrow().images.loading()
    }

    /// Lays out again if remote images arrived. True when it did, so the caller measures the new page.
    pub fn take_images(&self) -> bool {
        let mut st = self.st.borrow_mut();
        let changed = st.images.poll();
        if changed {
            self.relayout(&mut st);
        }
        changed
    }

    /// Takes hold of a wide block's scroll bar, or of a zoomed diagram to pan it.
    pub fn code_grab(&self, x: f64, y: f64, slack: f64) -> Option<Vec<Rect>> {
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        let s = self.scale() as f32;
        st.held = None;
        st.pan = None;
        let (x, y, slack) = (self.px(x), self.px(y), self.px(slack));
        if let Some(i) = Self::zoomed_at(st, x, y) {
            st.pan = Some((i, x, y));
            return Some(vec![]);
        }
        let i = st.page.hscroll.iter().position(|h| h.max > 0.0 && x >= h.x && x <= h.x + h.w && y + slack >= h.bar_y && y - slack <= h.bar_y + HScroll::BAR * s)?;
        st.held = Some(i);
        // A press on the thumb holds it where it is. A press on the track centers the thumb there first.
        let (left, width) = self.thumb(st, i);
        st.grip = if x >= left && x <= left + width { x - (left + width / 2.0) } else { 0.0 };
        self.bar_set(st, i, x - st.grip);
        Some(vec![self.region(st, i)])
    }

    pub fn code_drag(&self, x: f64, y: f64) -> Vec<Rect> {
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        let (x, y) = (self.px(x), self.px(y));
        if let Some((i, px, py)) = st.pan {
            st.pan = Some((i, x, y));
            return self.pan_by(st, i, x - px, y - py).into_iter().collect();
        }
        let Some(i) = st.held else { return vec![] };
        self.bar_set(st, i, x - st.grip);
        vec![self.region(st, i)]
    }

    pub fn code_release(&self) {
        let mut st = self.st.borrow_mut();
        st.held = None;
        st.pan = None;
    }

    /// Scrolls the wide block under the point sideways, or pans the zoomed diagram there.
    pub fn code_scroll(&self, x: f64, y: f64, d: f64) -> Vec<Rect> {
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        let (x, y, d) = (self.px(x), self.px(y), self.px(d));
        if let Some(i) = Self::zoomed_at(st, x, y) {
            return self.pan_by(st, i, -d, 0.0).into_iter().collect();
        }
        let hit = st.page.hscroll.iter().position(|h| h.max > 0.0 && x >= h.x && x <= h.x + h.w && y >= h.y && y <= h.y + h.h);
        hit.filter(|&i| self.shift(st, i, d)).map(|i| vec![self.region(st, i)]).unwrap_or_default()
    }

    pub fn code_scroll_view(&self, top: f64, bottom: f64, d: f64) -> Vec<Rect> {
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        let (top, bottom, d) = (self.px(top), self.px(bottom), self.px(d));
        let mut out = vec![];
        for i in 0..st.page.hscroll.len() {
            let h = &st.page.hscroll[i];
            if h.y > bottom || h.y + h.h < top {
                continue;
            }
            if self.shift(st, i, d) {
                out.push(self.region(st, i));
            }
        }
        out
    }

    /// The wide blocks' sideways offsets in CSS pixels, in page order, for `code_restore`, which may run at another scale.
    pub fn code_positions(&self) -> Vec<f32> {
        let s = self.scale() as f32;
        let st = self.st.borrow();
        st.ov.hoff.iter().zip(&st.page.hscroll).map(|(o, h)| (o - h.start) / s).collect()
    }

    pub fn code_restore(&self, saved: &[f32]) {
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        for (i, &v) in saved.iter().enumerate() {
            if let (Some(o), Some(h)) = (st.ov.hoff.get_mut(i), st.page.hscroll.get(i)) {
                *o = (h.start + v * self.scale() as f32).clamp(0.0, h.max);
            }
        }
    }

    pub fn press(&self, x: f64, y: f64) -> Press {
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        let (x, y) = (self.px(x), self.px(y));
        if let Some(b) = st.page.buttons.iter().position(|b| b.hit(x, y)) {
            let (kind, data) = (st.page.buttons[b].kind, st.page.buttons[b].data);
            return match kind {
                BtnKind::CopyCode | BtnKind::CopyDiagram => {
                    let mut rects = vec![];
                    if let Some(old) = st.ov.copied_btn.replace(b) {
                        rects.push(self.btn_rect(st, old));
                    }
                    rects.push(self.btn_rect(st, b));
                    let label = if kind == BtnKind::CopyCode { "the code" } else { "the diagram source" };
                    Press::Copy { text: st.page.copies.get(data).cloned().unwrap_or_default(), rects, label: label.into() }
                }
                BtnKind::Expand => Press::Expand(data),
                BtnKind::ZoomIn | BtnKind::ZoomOut | BtnKind::ZoomReset => {
                    let now = st.views.get(&data).map_or_else(|| st.page.diagrams[data].fit, |v| v.z);
                    let z = match kind {
                        BtnKind::ZoomIn => now * ZOOM_STEP,
                        BtnKind::ZoomOut => now / ZOOM_STEP,
                        _ => 0.0,
                    };
                    Press::Redraw(self.zoom_to(st, data, z).into_iter().collect())
                }
            };
        }
        if let Some(id) = st.page.toggles.iter().find(|t| x >= t.0 && x <= t.0 + t.2 && y >= t.1 && y <= t.1 + t.3).map(|t| t.4) {
            if !st.toggled.remove(&id) {
                st.toggled.insert(id);
            }
            self.relayout(st);
            return Press::Other;
        }
        Press::Nothing
    }

    fn region(&self, st: &State, i: usize) -> Rect {
        let h = &st.page.hscroll[i];
        // The block's box holds its scroll bar too.
        self.css((h.x, h.y, h.w, h.h))
    }

    fn shift(&self, st: &mut State, i: usize, d: f32) -> bool {
        let max = st.page.hscroll[i].max;
        let n = (st.ov.hoff[i] + d).clamp(0.0, max);
        let moved = (n - st.ov.hoff[i]).abs() > 0.01;
        st.ov.hoff[i] = n;
        moved
    }

    fn thumb(&self, st: &State, i: usize) -> (f32, f32) {
        st.page.hscroll[i].thumb(st.ov.hoff[i], self.scale() as f32)
    }

    fn bar_set(&self, st: &mut State, i: usize, x: f32) {
        let (tx, tw, thumb) = st.page.hscroll[i].track(self.scale() as f32);
        let r = ((x - tx - thumb / 2.0) / (tw - thumb).max(1.0)).clamp(0.0, 1.0);
        st.ov.hoff[i] = r * st.page.hscroll[i].max;
    }
}

/// A page can have 100,000 matches, and measuring text is slow, so each tile measures only its own.
fn overlay(st: &mut State, top: f32, bottom: f32, items: &[u32]) {
    st.ov.marks.clear();
    st.ov.sel.clear();
    if st.matches.is_empty() && st.sel.is_none() {
        return;
    }
    let texts = items.iter().map(|&i| &st.page.items[i as usize]).filter_map(|it| match it.k {
        Kind::Text { tx, .. } if tx != NO_TEXT => Some((tx, tx, it.h)),
        _ => None,
    });
    let Some((lo, hi, tall)) = texts.reduce(|a, b| (a.0.min(b.0), a.1.max(b.1), a.2.max(b.2))) else { return };
    let (i, j) = (st.runs.partition_point(|r| r.0 < lo), st.runs.partition_point(|r| r.0 <= hi));
    // A box joins the text of its whole line, and small text beside tall text can sit past the edge.
    let beside = |r: &&(usize, usize, u32)| {
        let it = &st.page.items[r.2 as usize];
        it.y <= bottom + 2.0 * tall && it.y + it.h >= top - 2.0 * tall
    };
    let i = i - st.runs[..i].iter().rev().take_while(beside).count();
    let j = j + st.runs[j..].iter().take_while(beside).count();
    let (lo, hi) = (st.runs[i].0, st.runs[j - 1].0 + st.runs[j - 1].1);
    let from = st.matches.partition_point(|m| m.1 <= lo);
    let to = st.matches.partition_point(|m| m.0 < hi);
    for i in from..to {
        let (a, b) = st.matches[i];
        let cur = Some(i) == st.cur;
        for r in match_rects(st, a, b) {
            st.ov.marks.push((r.0 + dx(st, r.4), r.1, r.2, r.3, cur));
        }
    }
    if let Some((a, b)) = st.sel {
        st.ov.sel = match_rects(st, a.max(lo), b.min(hi)).into_iter().map(|r| (r.0 + dx(st, r.4), r.1, r.2, r.3)).collect();
    }
}

/// Unlike `match_rects`, this measures no text.
fn extent(st: &State, a: usize, b: usize) -> Option<(f32, f32)> {
    let from = st.runs.partition_point(|r| r.0 + r.1 <= a);
    let items = st.runs[from..].iter().take_while(|r| r.0 < b).filter(|r| r.1 > 0).map(|r| &st.page.items[r.2 as usize]);
    // A table cell can start above the cell before it, so the first item isn't always the top one.
    items.map(|it| (it.y, it.y + it.h)).reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)))
}

fn dx(st: &State, clip: u16) -> f32 {
    if clip > 0 { -st.ov.hoff.get(clip as usize - 1).copied().unwrap_or(0.0) } else { 0.0 }
}

fn in_clip(st: &State, clip: u16, x: f32, y: f32) -> bool {
    clip == 0 || {
        let hs = &st.page.hscroll[clip as usize - 1];
        x >= hs.x && x <= hs.x + hs.w && y >= hs.y && y <= hs.y + hs.h
    }
}

/// The part of a box between `top` and `bottom`, and inside its scrolled block for a `clip` past 0.
fn shown_part(st: &State, (x, y, w, h): (f32, f32, f32, f32), clip: u16, top: f32, bottom: f32) -> Option<(f32, f32, f32, f32)> {
    let (mut x0, mut y0, mut x1, mut y1) = (x, y.max(top), x + w, (y + h).min(bottom));
    if clip > 0 {
        let hs = &st.page.hscroll[clip as usize - 1];
        (x0, y0, x1, y1) = (x0.max(hs.x), y0.max(hs.y), x1.min(hs.x + hs.w), y1.min(hs.y + hs.h));
    }
    (x1 > x0 && y1 > y0).then_some((x0, y0, x1 - x0, y1 - y0))
}

fn link_at(st: &State, x: f32, y: f32) -> Option<u32> {
    st.page
        .links
        .iter()
        .find(|l| {
            let d = dx(st, l.clip);
            x >= l.x + d && x <= l.x + d + l.w && y >= l.y && y <= l.y + l.h && in_clip(st, l.clip, x, y)
        })
        .map(|l| l.link)
}

fn pointer(st: &State, x: f32, y: f32) -> Pointer {
    let p = &st.page;
    let on = |bx: f32, by: f32, bw: f32, bh: f32| x >= bx && x <= bx + bw && y >= by && y <= by + bh;
    if p.buttons.iter().any(|b| b.hit(x, y)) || link_at(st, x, y).is_some() || p.toggles.iter().any(|t| on(t.0, t.1, t.2, t.3)) {
        return Pointer::Hand;
    }
    for &(_, _, it) in &st.runs {
        let item = &p.items[it as usize];
        let d = dx(st, item.clip);
        if on(item.x + d, item.y, item.w, item.h) && in_clip(st, item.clip, x, y) {
            return Pointer::Text;
        }
    }
    Pointer::Default
}

fn build_runs(page: &Page) -> Vec<(usize, usize, u32)> {
    let mut v = vec![];
    for (i, it) in page.items.iter().enumerate() {
        if let Kind::Text { s, tx, .. } = &it.k
            && *tx != NO_TEXT
        {
            v.push((*tx, s.chars().count(), i as u32));
        }
    }
    v.sort_by_key(|r| r.0);
    v
}

const NEAR: usize = 200;

fn same_line(a: (f32, f32), b: (f32, f32)) -> bool {
    ((a.0 + a.1 / 2.0) - (b.0 + b.1 / 2.0)).abs() < a.1.min(b.1) / 2.0
}

fn match_rects(st: &mut State, a: usize, b: usize) -> Vec<(f32, f32, f32, f32, u16)> {
    type Span = (f32, f32, f32, f32);
    struct Line {
        spans: Vec<Span>,
        y: f32,
        h: f32,
        clip: u16,
        runs: (usize, usize),
        rtl: bool,
    }
    let mut lines: Vec<Line> = vec![];
    let start = st.runs.partition_point(|r| r.0 + r.1 <= a);
    for ri in start..st.runs.len() {
        let (tx, len, it) = st.runs[ri];
        if tx >= b {
            break;
        }
        let item = &st.page.items[it as usize];
        let Kind::Text { s, f, .. } = &item.k else { continue };
        let (ls, le) = (a.max(tx) - tx, b.min(tx + len) - tx);
        if ls >= le {
            continue;
        }
        let x0 = st.fonts.char_x(*f, s, ls);
        let x1 = st.fonts.char_x(*f, s, le);
        let rtl = !f.lead.is_empty() || bidi::has_rtl(s);
        let span = (item.x + x0.min(x1), item.x + x0.max(x1), item.y, item.y + item.h);
        // Inline code sits a little lower and shorter, so the line test compares centers.
        if let Some(l) = lines.last_mut()
            && l.clip == item.clip
            && same_line((l.y, l.h), (item.y, item.h))
        {
            let (top, bottom) = (l.y.min(item.y), (l.y + l.h).max(item.y + item.h));
            (l.y, l.h, l.runs.1) = (top, bottom - top, ri);
            l.rtl |= rtl || l.spans.last().is_some_and(|p| span.0 < p.0);
            l.spans.push(span);
            continue;
        }
        lines.push(Line { spans: vec![span], y: item.y, h: item.h, clip: item.clip, runs: (ri, ri), rtl });
    }
    let mut out = vec![];
    for mut l in lines {
        let mut others = vec![];
        if l.rtl && l.spans.len() > 1 {
            l.spans.sort_by(|a, b| a.0.total_cmp(&b.0));
            let item = |ri: usize| &st.page.items[st.runs[ri].2 as usize];
            let on = |ri: &usize| item(*ri).clip == l.clip && same_line((l.y, l.h), (item(*ri).y, item(*ri).h));
            let before = (0..l.runs.0).rev().take(NEAR).take_while(on);
            let after = (l.runs.1 + 1..st.runs.len()).take(NEAR).take_while(on);
            others = before.chain(l.runs.0..=l.runs.1).chain(after).map(|ri| (item(ri).x, item(ri).x + item(ri).w)).collect();
            others.sort_by(|a, b| a.0.total_cmp(&b.0));
        }
        // Words are separate items: join a word to the one left of it, so the space between them highlights too.
        // A gap wider than a line is tall (between table cells) stays a gap.
        let rect = |(x0, x1, top, bottom): Span| (x0, top, x1 - x0, bottom - top, l.clip);
        let mut joined: Option<Span> = None;
        for span in l.spans {
            if let Some(so_far) = joined {
                let (left, right, top, bottom) = so_far;
                let slack = l.h / 20.0;
                let next = others.partition_point(|o| o.1 <= right + slack);
                let blocked = others.get(next).is_some_and(|o| o.0 < span.0 - slack);
                if span.0 - right < (bottom - top).max(span.3 - span.2) && !blocked {
                    joined = Some((left, right.max(span.1), top.min(span.2), bottom.max(span.3)));
                    continue;
                }
                out.push(rect(so_far));
            }
            joined = Some(span);
        }
        out.extend(joined.map(rect));
    }
    out
}

struct Hit {
    at: usize,
    phrases: Vec<(usize, Option<usize>)>,
}

fn dragged(p: &Hit, q: &Hit) -> (usize, usize) {
    let shared = p.phrases.iter().zip(&q.phrases).take_while(|(a, b)| a.0 == b.0).count();
    let end = |h: &Hit| h.phrases[shared..].iter().find_map(|p| p.1).unwrap_or(h.at);
    let (p, q) = (end(p), end(q));
    (p.min(q), p.max(q))
}

fn phrase_edge(st: &State, ri: usize, depth: usize, x: f32) -> Option<usize> {
    let item = |ri: usize| &st.page.items[st.runs[ri].2 as usize];
    let phrase = item(ri).phrases[depth];
    let on = |i: &usize| item(*i).phrases.get(depth) == Some(&phrase);
    let first = (0..ri).rev().take_while(on).last().unwrap_or(ri);
    let last = (ri + 1..st.runs.len()).take_while(on).last().unwrap_or(ri);
    let left = (first..=last).map(|i| item(i).x).fold(f32::INFINITY, f32::min);
    let right = (first..=last).map(|i| item(i).x + item(i).w).fold(f32::NEG_INFINITY, f32::max);
    let on_left = (x - left).abs() < 0.5;
    if !on_left && (x - right).abs() >= 0.5 {
        return None;
    }
    let (tx, len, _) = st.runs[last];
    Some(if on_left == phrase.in_rtl { tx + len } else { st.runs[first].0 })
}

fn hit_char(st: &mut State, px: f32, py: f32) -> Option<Hit> {
    let mut best: Option<(f32, usize)> = None;
    for (ri, &(_, _, it)) in st.runs.iter().enumerate() {
        let item = &st.page.items[it as usize];
        let x = item.x + dx(st, item.clip);
        // Rows first, then the nearest run along the row, so a point past a line's end lands at that end.
        let across = if px < x {
            x - px
        } else if px > x + item.w {
            px - x - item.w
        } else {
            0.0
        } * 0.001;
        let d = if py >= item.y && py <= item.y + item.h { across } else { (py - (item.y + item.h / 2.0)).abs() + across };
        if best.is_none_or(|b| d < b.0) {
            best = Some((d, ri));
        }
    }
    let (_, ri) = best?;
    let (tx, len, it) = st.runs[ri];
    let d = dx(st, st.page.items[it as usize].clip);
    let item = &st.page.items[it as usize];
    let Kind::Text { s, f, .. } = &item.k else { return None };
    let (s, f, left, rel) = (s.clone(), *f, item.x, px - item.x - d);
    let ids: Vec<usize> = item.phrases.iter().map(|p| p.id).collect();
    let mut idx = 0;
    let mut nearest = f32::INFINITY;
    for i in 0..=len {
        let d = (st.fonts.char_x(f, &s, i) - rel).abs();
        if d <= nearest {
            (nearest, idx) = (d, i);
        }
    }
    let x = left + st.fonts.char_x(f, &s, idx);
    let phrases = ids.into_iter().enumerate().map(|(depth, id)| (id, phrase_edge(st, ri, depth, x))).collect();
    Some(Hit { at: tx + idx, phrases })
}

fn word_at(t: &[char], i: usize) -> (usize, usize) {
    if t.is_empty() {
        return (0, 0);
    }
    let i = i.min(t.len() - 1);
    let w = |c: char| c.is_alphanumeric() || c == '_';
    if !w(t[i]) {
        return (i, i + 1);
    }
    let (mut a, mut b) = (i, i);
    while a > 0 && w(t[a - 1]) {
        a -= 1;
    }
    while b < t.len() && w(t[b]) {
        b += 1;
    }
    (a, b)
}

/// Smart case: a query with no capitals ignores case. Whitespace in the query matches any run of whitespace.
fn find_all(t: &[char], q: &str) -> Vec<(usize, usize)> {
    let qc: Vec<char> = q.chars().collect();
    let ci = !q.chars().any(char::is_uppercase);
    let eq = |a: char, b: char| if ci { a == b || a.to_lowercase().eq(b.to_lowercase()) } else { a == b };
    let mut out = vec![];
    if qc.iter().all(|c| c.is_whitespace()) {
        return out;
    }
    let mut i = 0;
    while i < t.len() {
        let (mut j, mut qi, mut ok) = (i, 0, true);
        while qi < qc.len() {
            if qc[qi].is_whitespace() {
                // A space in the query spans spaces and soft breaks, not a block or table cell boundary.
                let gap = |c: char| c.is_whitespace() && c != '\n' && c != '\t';
                if j >= t.len() || !gap(t[j]) {
                    ok = false;
                    break;
                }
                while j < t.len() && gap(t[j]) {
                    j += 1;
                }
                while qi < qc.len() && qc[qi].is_whitespace() {
                    qi += 1;
                }
            } else {
                if j >= t.len() || !eq(t[j], qc[qi]) {
                    ok = false;
                    break;
                }
                j += 1;
                qi += 1;
            }
        }
        if ok && j > i {
            out.push((i, j));
            i = j;
        } else {
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tile_places_only_the_boxes_it_shows() {
        let e = Engine::new(640.0, 2.0, false);
        let src = format!("```\n{}```\n", "a worker b worker\n".repeat(2000));
        e.load(&src, Path::new("."), e.frame(), crate::theme::builtin("github-light").unwrap(), doc::Callouts::Github);
        let h = e.layout().height;
        assert_eq!(e.find("worker", None).len(), 4000);
        e.reselect(Select::Range(0.0, 0.0, 640.0, h));
        assert!(e.snapshot(h / 2.0, 200.0, 2.0, |n| Some(vec![0; n])).is_some());
        let st = e.st.borrow();
        assert!((10..100).contains(&st.ov.marks.len()), "{} marks", st.ov.marks.len());
        assert!((5..50).contains(&st.ov.sel.len()), "{} selection boxes", st.ov.sel.len());
    }
}
