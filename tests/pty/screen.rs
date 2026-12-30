//! A model of the terminal: what a reader sees after the bytes `mdd` wrote, and what no terminal should be sent.

use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    pub text: String,
    pub pen: String,
    pub link: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placed {
    pub row: usize,
    pub col: usize,
    pub rows: usize,
    pub cols: usize,
    pub z: i32,
}

#[derive(Default)]
pub struct Screen {
    pub rows: usize,
    pub cols: usize,
    pub cells: Vec<Vec<Option<Cell>>>,
    pub at: (usize, usize),
    pub title: String,
    pub pointer: String,
    pub copied: Vec<String>,
    pub modes: BTreeSet<String>,
    /// Kitty keyboard flags pushed and not yet popped.
    pub keyboard: i32,
    /// Each image the terminal holds: its size in pixels.
    pub images: BTreeMap<u32, (usize, usize)>,
    pub placed: BTreeMap<(u32, u32), Placed>,
    /// The most bytes of pixels held at once.
    pub peak: usize,
    /// What a terminal would show wrong, or not know.
    pub faults: Vec<String>,
    pub clears: usize,
    pen: BTreeMap<&'static str, String>,
    linked: bool,
    saved: (usize, usize),
    sending: Option<(u32, String, String)>,
    /// Images that went from the screen outside a synchronized update, until the page leaves the screen.
    torn: Option<String>,
    rest: Vec<u8>,
}

impl Screen {
    pub fn new(cols: usize, rows: usize) -> Screen {
        Screen { rows, cols, cells: vec![vec![None; cols]; rows], modes: ["7", "25"].map(String::from).into(), pointer: "left_ptr".into(), ..Screen::default() }
    }

    pub fn resize(&mut self, cols: usize, rows: usize) {
        (self.cols, self.rows) = (cols, rows);
        self.cells.resize(rows, vec![None; cols]);
        for r in &mut self.cells {
            r.resize(cols, None);
        }
    }

    pub fn line(&self, row: usize) -> String {
        self.cells[row].iter().map(|c| c.as_ref().map_or(" ", |c| c.text.as_str())).collect()
    }

    pub fn text(&self) -> String {
        (0..self.rows).map(|r| self.line(r).trim_end().to_string() + "\n").collect()
    }

    /// The 1-based column and row of `needle`, as a mouse report names them.
    pub fn find(&self, needle: &str) -> Option<(usize, usize)> {
        (0..self.rows).find_map(|r| {
            let cells: Vec<&str> = self.cells[r].iter().map(|c| c.as_ref().map_or(" ", |c| c.text.as_str())).collect();
            (0..self.cols).find(|&c| cells[c..].concat().starts_with(needle)).map(|c| (c + 1, r + 1))
        })
    }

    /// Everything a reader sees but the pictures' pixels, which `mdd` itself checks.
    pub fn shown(&self) -> String {
        let mut out = String::new();
        for (r, row) in self.cells.iter().enumerate() {
            let mut pen = "";
            out.push_str(&format!("{:>3} ", r + 1));
            for c in row {
                let (t, p) = c.as_ref().map_or((" ", ""), |c| (c.text.as_str(), c.pen.as_str()));
                if p != pen {
                    out.push_str(&format!("<{p}>"));
                    pen = p;
                }
                out.push_str(t);
            }
            out.push('\n');
        }
        let mut covered: Vec<String> = (0..self.rows).map(|r| if self.placed.values().any(|p| (p.row..p.row + p.rows).contains(&r)) { "#" } else { "." }.to_string()).collect();
        covered.push(format!(" pointer {:?} title {:?} modes {:?}", self.pointer, self.title, self.modes));
        out + &covered.concat()
    }

    fn fault(&mut self, what: String) {
        if !self.faults.contains(&what) {
            self.faults.push(what);
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) {
        let mut all = std::mem::take(&mut self.rest);
        all.extend_from_slice(bytes);
        let mut i = 0;
        while i < all.len() {
            let Some(n) = self.one(&all[i..]) else { break };
            i += n;
        }
        self.rest = all.split_off(i);
    }

    /// Returns the length of the first character or sequence, or None when it isn't all there yet.
    fn one(&mut self, b: &[u8]) -> Option<usize> {
        match b[0] {
            0x1b => match *b.get(1)? {
                b'[' => {
                    let end = 2 + b[2..].iter().position(|c| (0x40..0x7f).contains(c))?;
                    self.csi(&String::from_utf8_lossy(&b[2..end]), b[end]);
                    Some(end + 1)
                }
                kind @ (b']' | b'_' | b'P') => {
                    let end = 2 + b[2..].iter().position(|&c| c == 0x1b || (c == 7 && kind == b']'))?;
                    if b[end] == 0x1b && *b.get(end + 1)? != b'\\' {
                        self.fault("a sequence inside another".into());
                    }
                    let body = String::from_utf8_lossy(&b[2..end]).into_owned();
                    match kind {
                        b']' => self.osc(&body),
                        b'_' => self.apc(&body),
                        _ => self.fault(format!("unknown DCS {body:?}")),
                    }
                    Some(end + if b[end] == 7 { 1 } else { 2 })
                }
                b'7' => {
                    self.saved = self.at;
                    Some(2)
                }
                b'8' => {
                    self.at = self.saved;
                    Some(2)
                }
                c => {
                    self.fault(format!("unknown escape ESC {:?}", char::from(c)));
                    Some(2)
                }
            },
            b'\r' => {
                self.at.1 = 0;
                Some(1)
            }
            b'\n' => {
                if self.modes.contains("1049") {
                    self.fault("a line feed on the full screen".into());
                }
                self.at.0 = (self.at.0 + 1).min(self.rows - 1);
                Some(1)
            }
            c if c < 0x20 || c == 0x7f => {
                self.fault(format!("a control character {c:#04x}"));
                Some(1)
            }
            c => {
                let n = match c {
                    0..0x80 => 1,
                    0xc0..0xe0 => 2,
                    0xe0..0xf0 => 3,
                    _ => 4,
                };
                let t = String::from_utf8_lossy(b.get(..n)?).into_owned();
                self.put(&t);
                Some(n)
            }
        }
    }

    fn put(&mut self, t: &str) {
        let width = mddog::term::width(t);
        let (r, c) = self.at;
        if !self.modes.contains("1049") {
            return;
        }
        if t.chars().all(|c| ('\u{80}'..'\u{a0}').contains(&c) || ('\u{202a}'..='\u{202e}').contains(&c) || ('\u{2066}'..='\u{2069}').contains(&c)) {
            return self.fault(format!("a character that steers the terminal {t:?}"));
        }
        if self.modes.contains("7") {
            self.fault("draws with line wrap on, so a full row scrolls the screen".into());
        }
        if r >= self.rows || c + width > self.cols {
            let row = self.line(r.min(self.rows - 1));
            return self.fault(format!("{t:?} is past the right edge of row {}: {row:?}", r + 1));
        }
        if width == 0 {
            if let Some(Some(cell)) = c.checked_sub(1).and_then(|c| self.cells[r].get_mut(c)) {
                cell.text.push_str(t);
            }
            return;
        }
        let pen = self.pen.values().cloned().collect::<Vec<_>>().join(" ");
        self.cells[r][c] = Some(Cell { text: t.into(), pen: pen.clone(), link: self.linked });
        for k in 1..width {
            self.cells[r][c + k] = Some(Cell { text: String::new(), pen: pen.clone(), link: self.linked });
        }
        self.at.1 = c + width;
    }

    fn blank(&self) -> Cell {
        let bg = self.pen.get("bg").cloned().unwrap_or_default();
        Cell { text: " ".into(), pen: bg, link: false }
    }

    fn csi(&mut self, p: &str, last: u8) {
        let n = |i: usize, or: usize| p.split(';').nth(i).and_then(|v| v.parse().ok()).filter(|&v: &usize| v > 0).unwrap_or(or);
        match last {
            b'H' => {
                self.at = (n(0, 1) - 1, n(1, 1) - 1);
                if self.at.0 >= self.rows || self.at.1 > self.cols {
                    self.fault(format!("the cursor goes to {p:?} on a screen of {}x{}", self.cols, self.rows));
                    self.at = (self.at.0.min(self.rows - 1), self.at.1.min(self.cols - 1));
                }
            }
            b'J' | b'K' => {
                let blank = Some(self.blank());
                let (r, c) = self.at;
                let (rows, whole) = match (last, p) {
                    (b'K', "" | "0") => (r..r + 1, false),
                    (b'K', "2") => (r..r + 1, true),
                    (b'J', "" | "0") => (r..self.rows, false),
                    (b'J', "2") => (0..self.rows, true),
                    _ => return self.fault(format!("unknown CSI {p}{}", char::from(last))),
                };
                self.clears += usize::from(last == b'J' && (whole || (r, c) == (0, 0)));
                for y in rows {
                    let from = if y == r && !whole { c.min(self.cols) } else { 0 };
                    self.cells[y][from..].fill(blank.clone());
                }
            }
            b'X' => {
                let blank = Some(self.blank());
                let (r, c) = self.at;
                let end = (c + n(0, 1)).min(self.cols);
                self.cells[r][c..end].fill(blank);
            }
            b'm' => self.sgr(p),
            b'h' | b'l' if p.starts_with('?') => {
                for m in p[1..].split(';') {
                    let on = last == b'h';
                    if m == "2026"
                        && on
                        && let Some(torn) = self.torn.take()
                    {
                        self.fault(torn);
                    }
                    if m == "1049" {
                        self.torn = None;
                        self.cells = vec![vec![None; self.cols]; self.rows];
                        if !on {
                            self.placed.clear();
                        }
                    }
                    if on {
                        self.modes.insert(m.into())
                    } else {
                        self.modes.remove(m)
                    };
                }
            }
            b'u' if p.starts_with('>') => self.keyboard += 1,
            b'u' if p.starts_with('<') => self.keyboard -= 1,
            // Questions, and saving and restoring the title.
            b'n' | b'c' | b'q' | b't' | b'p' => {}
            _ => self.fault(format!("unknown CSI {p}{}", char::from(last))),
        }
    }

    fn sgr(&mut self, p: &str) {
        let v: Vec<&str> = if p.is_empty() { vec!["0"] } else { p.split(';').collect() };
        let mut i = 0;
        while i < v.len() {
            match v[i] {
                "0" => self.pen.clear(),
                "38" | "48" if v.get(i + 1) == Some(&"2") && v.len() >= i + 5 => {
                    let key = if v[i] == "38" { "fg" } else { "bg" };
                    self.pen.insert(key, format!("{key}={}", v[i + 2..i + 5].join(",")));
                    i += 4;
                }
                "1" => drop(self.pen.insert("bold", "bold".into())),
                "2" => drop(self.pen.insert("dim", "dim".into())),
                "3" => drop(self.pen.insert("italic", "italic".into())),
                "7" => drop(self.pen.insert("inverse", "inverse".into())),
                "22" => {
                    self.pen.remove("bold");
                    self.pen.remove("dim");
                }
                "23" => drop(self.pen.remove("italic")),
                "24" => drop(self.pen.remove("underline")),
                "27" => drop(self.pen.remove("inverse")),
                "39" => drop(self.pen.remove("fg")),
                "49" => drop(self.pen.remove("bg")),
                u if u == "4" || u.starts_with("4:") => drop(self.pen.insert("underline", "underline".into())),
                u if u.starts_with("58") => {}
                other => self.fault(format!("unknown SGR {other} in {p}")),
            }
            i += 1;
        }
    }

    fn osc(&mut self, body: &str) {
        let (kind, rest) = body.split_once(';').unwrap_or((body, ""));
        match kind {
            "2" => self.title = rest.into(),
            "8" => self.linked = rest.split_once(';').is_some_and(|(_, url)| !url.is_empty()),
            // An empty name also puts the usual arrow back.
            "22" => self.pointer = if rest.is_empty() { "left_ptr" } else { rest }.into(),
            "52" => self.copied.push(rest.into()),
            "10" | "11" | "7577" => {}
            _ => self.fault(format!("unknown OSC {body:?}")),
        }
    }

    fn held(&self) -> usize {
        self.images.values().map(|(w, h)| w * h * 4).sum()
    }

    fn apc(&mut self, body: &str) {
        let Some(body) = body.strip_prefix('G') else { return self.fault(format!("unknown APC {body:?}")) };
        let (keys, data) = body.split_once(';').unwrap_or((body, ""));
        let key = |k: &str| keys.split(',').find_map(|kv| kv.strip_prefix(k)?.strip_prefix('='));
        let num = |k: &str| key(k).and_then(|v| v.parse::<usize>().ok()).unwrap_or(0);
        let id = num("i") as u32;
        match key("a") {
            Some("q") => {}
            None | Some("t") => {
                let (id, first, mut sent) = match (key("a"), self.sending.take()) {
                    (None, Some(s)) => s,
                    (None, None) => return self.fault("a chunk of no image".into()),
                    (Some(_), old) => {
                        if old.is_some() {
                            self.fault("an image cut off by another".into());
                        }
                        (id, keys.to_string(), String::new())
                    }
                };
                sent.push_str(data);
                if num("m") == 1 {
                    self.sending = Some((id, first, sent));
                    return;
                }
                if key("t") == Some("s") {
                    let name = std::ffi::CString::new(unbase64(&sent)).unwrap();
                    // SAFETY: name is a NUL-terminated string that outlives the call.
                    if unsafe { libc::shm_unlink(name.as_ptr()) } != 0 {
                        self.fault(format!("image {id} names shared memory that is not there"));
                    }
                }
                let field = |k: &str| first.split(',').find_map(|kv| kv.strip_prefix(k)?.strip_prefix('=')?.parse::<usize>().ok());
                let size = match (field("s"), field("v")) {
                    (Some(w), Some(h)) => (w, h),
                    // A PNG names its size in its first chunk.
                    _ => {
                        let head = unbase64(&sent[..sent.len().min(64)]);
                        let be = |at: usize| u32::from_be_bytes(head[at..at + 4].try_into().unwrap()) as usize;
                        (be(16), be(20))
                    }
                };
                if self.images.insert(id, size).is_some() {
                    self.fault(format!("image {id} is sent over a live one"));
                }
                self.peak = self.peak.max(self.held());
            }
            Some("p") => {
                let Some(&(w, h)) = self.images.get(&id) else { return self.fault(format!("places image {id}, which the terminal doesn't have")) };
                if num("x") + num("w") > w || num("y") + num("h") > h {
                    self.fault(format!("image {id} of {w}x{h} is cut at {keys:?}"));
                }
                let p = Placed { row: self.at.0, col: self.at.1, rows: num("r"), cols: num("c"), z: key("z").and_then(|z| z.parse().ok()).unwrap_or(0) };
                if p.row + p.rows > self.rows || p.col + p.cols > self.cols {
                    self.fault(format!("image {id} runs off the screen: {p:?}"));
                }
                self.placed.insert((id, num("p") as u32), p);
            }
            Some("d") => {
                let what = key("d").unwrap_or_default();
                let place = key("p").and_then(|p| p.parse::<u32>().ok());
                if !["i", "I"].contains(&what) || id == 0 {
                    self.fault(format!("deletes more than one image: {keys}"));
                }
                if what == "i" && place.is_none() {
                    // iTerm2 drops the image with its last placement.
                    self.fault(format!("deletes every placement of an image and not one: {keys}"));
                }
                let was = self.placed.len();
                self.placed.retain(|k, _| k.0 != id || place.is_some_and(|p| p != k.1));
                // Closing the file list takes its preview down before the page comes.
                let list = self.line(1).starts_with(" > ");
                if self.placed.len() < was && !self.modes.contains("2026") && !list {
                    self.torn = Some(format!("image {id} goes from the screen before its successor is there"));
                }
                if what == "I" {
                    self.images.remove(&id);
                }
            }
            _ => self.fault(format!("unknown graphics command {keys}")),
        }
    }
}

fn unbase64(s: &str) -> Vec<u8> {
    let six = |c: u8| match c {
        b'A'..=b'Z' => u32::from(c - b'A'),
        b'a'..=b'z' => u32::from(c - b'a') + 26,
        b'0'..=b'9' => u32::from(c - b'0') + 52,
        b'+' => 62,
        _ => 63,
    };
    s.trim_end_matches('=').as_bytes().chunks(4).flat_map(|c| (c.iter().fold(0, |n, &b| (n << 6) | six(b)) << (6 * (4 - c.len()))).to_be_bytes()[1..c.len()].to_vec()).collect()
}
