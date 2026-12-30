//! Uses the viewer as a reader does, in a model of the terminal. After each step the screen must hold what a
//! fresh drawing of the same page holds, so state that a change forgot to update shows here.
#![allow(clippy::unwrap_used, reason = "a failed step should fail the test")]

mod pty;

use pty::screen::Screen;
use pty::*;
use std::io::Write;
use std::path::PathBuf;

struct Walk {
    v: Viewer,
    dir: PathBuf,
    trace: PathBuf,
    read: usize,
    screen: Screen,
    log: String,
}

impl Drop for Walk {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Walk {
    fn start(name: &str, version: &str, env: &[(&str, &str)], files: &[(&str, &str)], args: &[&str]) -> Walk {
        let dir = std::env::temp_dir().join(format!("mddog-walk-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("mddog")).unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        for (f, text) in files {
            std::fs::write(dir.join(f), text).unwrap();
        }
        let trace = dir.join("trace.log");
        let (size, cell) = ((100_u16, 40_u16), (9, 19));
        let mut reply = String::from_utf8(probe_reply(cell)).unwrap().replace("libghostty", version);
        if version.starts_with("ghostty") {
            reply = reply.replace("i=4002;EINVAL", "i=4002;OK");
        }
        let reply = reply.into_bytes();
        let env: Vec<(&str, &str)> = [("MDDOG_TRACE", trace.to_str().unwrap()), ("XDG_CONFIG_HOME", dir.to_str().unwrap()), ("MDDOG_DISPLAY_SCALE", "1"), ("EDITOR", "true"), ("TERM_PROGRAM", "")]
            .into_iter()
            .chain(env.iter().copied())
            .collect();
        let v = start_replying(env!("CARGO_BIN_EXE_mdd").as_ref(), args, Some(&dir), size.0, cell, reply, &env, false);
        let mut w = Walk { v, dir: dir.clone(), trace: trace.clone(), read: 0, screen: Screen::new(size.0.into(), size.1.into()), log: String::new() };
        w.rest(0, "at rest");
        w
    }

    fn traced(&self) -> String {
        std::fs::read_to_string(&self.trace).unwrap_or_default()
    }

    fn rest(&mut self, from: usize, mark: &str) {
        until(&format!("after {}: no {mark:?}", self.log), || {
            died(&self.v.out.lock().unwrap()[self.read..]);
            self.traced().get(from..).is_some_and(|t| t.contains(mark))
        });
        self.v.tty.settle();
        self.sync();
    }

    fn sync(&mut self) {
        let out = self.v.out.lock().unwrap();
        self.screen.feed(&out[self.read..]);
        self.read = out.len();
        drop(out);
        if !self.screen.faults.is_empty() {
            let trace = self.traced();
            let last: Vec<&str> = trace.lines().rev().take(12).collect();
            panic!("after {}: {:#?}\n{}\nThe last lines of the trace, newest first:\n{}", self.log, self.screen.faults, self.screen.text(), last.join("\n"));
        }
    }

    fn keys(&mut self, keys: &str) -> &mut Walk {
        self.log = format!("{} {keys:?}", self.log);
        let from = self.traced().len();
        self.v.tty.write_all(keys.as_bytes()).unwrap();
        self.rest(from, "key ");
        self
    }

    fn resize(&mut self, cols: u16, rows: u16, cell: (u16, u16)) -> &mut Walk {
        self.log = format!("{} {cols}x{rows}@{}", self.log, cell.1);
        // A notice that ends during the resize is drawn for the old size.
        self.v.tty.idle();
        self.sync();
        let from = self.traced().len();
        self.screen.resize(cols.into(), rows.into());
        resize(&self.v.tty, libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: cols * cell.0, ws_ypixel: rows * cell.1 });
        self.rest(from, "mark resize");
        self
    }

    fn save(&mut self, file: &str, text: &str) -> &mut Walk {
        self.log = format!("{} save {file}", self.log);
        let from = self.traced().len();
        let tmp = self.dir.join("save.tmp");
        std::fs::write(&tmp, text).unwrap();
        std::fs::rename(&tmp, self.dir.join(file)).unwrap();
        self.rest(from, "mark reloaded");
        self
    }

    fn mouse(&mut self, button: u8, (col, row): (usize, usize), end: char) -> &mut Walk {
        self.keys(&format!("\x1b[<{button};{col};{row}{end}"))
    }

    /// Going to the editor and back draws the whole screen again.
    fn fresh(&mut self) -> &mut Walk {
        let was = self.screen.shown();
        let from = self.traced().len();
        self.v.tty.write_all(b"e").unwrap();
        self.rest(from, "editor exit");
        let now = self.screen.shown();
        if was != now {
            let diff: Vec<String> = was.lines().zip(now.lines()).filter(|(a, b)| a != b).map(|(a, b)| format!("was {a}\nnow {b}")).collect();
            panic!("after {}, a fresh screen differs:\n{}", self.log, diff.join("\n"));
        }
        self
    }

    fn quit(&mut self) {
        self.v.tty.write_all(b"q").unwrap();
        let ok = exits(&mut self.v.child);
        assert!(ok, "after {}", self.log);
        self.v.tty.closed();
        self.sync();
        assert_eq!(self.screen.modes, ["7", "25"].map(String::from).into(), "modes left on");
        assert_eq!(self.screen.keyboard, 0, "keyboard flags left on");
    }
}

fn page(sections: usize) -> String {
    let words = "The quick brown fox jumps over the lazy dog. ".repeat(12);
    let mut s = format!("# Walk\n\n{words}\n\n[to b](b.md#deep) and [down](#section-7) and [out](https://example.com)\n\n");
    for i in 1..=sections {
        s.push_str(&format!("## Section {i}\n\n{words}\n\n- item needle {i}\n- [ ] task\n\n"));
        if i % 4 == 1 {
            s.push_str(&format!("```rust\nfn wide() {{ let x = \"{}\"; }}\n```\n\n", "long ".repeat(60)));
        }
    }
    s
}

const B: &str = "# Other\n\ntext\n\n## Deep\n\nmore needle\n";
const DOWN: u8 = 65;

/// The keys, the mouse, resizes and saves, in an order that has each start while another's state is up.
fn walk(name: &str, version: &str, env: &[(&str, &str)]) {
    let long = page(12);
    let mut w = Walk::start(name, version, env, &[("a.md", &long), ("b.md", B)], &["a.md"]);
    w.fresh();
    w.keys("j").keys(" ").fresh();
    // A jump glides, and what comes in the middle of it ends it on a row.
    w.keys("Gk").keys("ggj").keys("GGgg").fresh();
    w.keys("t").mouse(DOWN, (60, 10), 'M').fresh();
    w.mouse(DOWN, (5, 10), 'M').fresh();
    w.resize(80, 30, (9, 19)).fresh();
    w.resize(100, 40, (9, 19)).fresh();
    w.keys("/nee");
    assert_eq!(w.screen.at.0 + 1, 40, "the cursor of the prompt is on another row");
    w.keys("dle\r").keys("n").keys("N").fresh();
    w.resize(100, 40, (10, 21)).fresh();
    w.save("a.md", &page(3)).fresh();
    w.save("a.md", "no headings, one needle\n").fresh();
    w.save("a.md", &long).fresh();
    w.keys("\x1b").keys("\x1b").fresh();
    w.keys("?").keys("j").resize(90, 35, (9, 19)).keys("?").fresh();
    w.keys("G").keys("\x10").mouse(DOWN, (20, 25), 'M').keys("b.md\r").fresh();
    w.keys("\x7f").fresh();
    w.keys("\t").fresh();
    w.keys("\x7f").keys("gg").fresh();
    w.keys("T").keys("j").fresh();
    w.quit();
}

#[test]
fn walk_in_herdr() {
    walk("herdr", "libghostty", &[("TERM_PROGRAM", "herdr")]);
}

#[test]
fn walk_in_ghostty() {
    walk("ghostty", "ghostty 1.3.0", &[]);
}
