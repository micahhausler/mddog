#![allow(clippy::unwrap_used, reason = "a failed step should fail the test")]

mod pty;

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use serde_json::Value;

/// A cache root for the app under test, so tests never write to the real one.
fn test_cache() -> std::path::PathBuf {
    std::env::temp_dir().join("mddog-test-cache")
}

fn png_size(path: &str) -> (u32, u32) {
    let b = std::fs::read(path).unwrap();
    (u32::from_be_bytes(b[16..20].try_into().unwrap()), u32::from_be_bytes(b[20..24].try_into().unwrap()))
}

/// `mdd --headless` on a file in a folder of its own. Both end with it.
struct Headless {
    child: Child,
    lines: std::sync::mpsc::Receiver<String>,
    dir: PathBuf,
}

impl Headless {
    fn start(name: &str, src: &str, args: &[&str], setup: impl FnOnce(&mut Command, &Path)) -> Headless {
        let dir = std::env::temp_dir().join(format!("mddog-headless-{name}-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("mddog")).unwrap();
        std::fs::write(dir.join("doc.md"), src).unwrap();
        let mut c = Command::new(env!("CARGO_BIN_EXE_mdd"));
        c.env("MDDOG_CACHE_DIR", test_cache()).env_remove("MDDOG_SCALE").env_remove("MDDOG_DISPLAY_SCALE");
        c.arg("--headless").args(args).arg("--").arg(dir.join("doc.md")).stdin(Stdio::piped()).stdout(Stdio::piped());
        setup(&mut c, &dir);
        let mut child = c.spawn().unwrap();
        // A reader thread, so a render that never comes fails the test instead of hanging it.
        let (tx, lines) = std::sync::mpsc::channel();
        let stdout = child.stdout.take().unwrap();
        std::thread::spawn(move || BufReader::new(stdout).lines().map_while(Result::ok).try_for_each(|l| tx.send(l)));
        Headless { child, lines, dir }
    }

    fn write(&self, src: &str) {
        std::fs::write(self.dir.join("doc.md"), src).unwrap();
    }

    fn next(&self) -> Value {
        serde_json::from_str(&self.lines.recv_timeout(pty::LIMIT).expect("no line within 30 s")).unwrap()
    }

    fn ask(&mut self, want: &[u32]) {
        writeln!(self.child.stdin.as_mut().unwrap(), "{}", serde_json::json!({ "want": want })).unwrap();
    }

    /// The tiles asked for, once all of them came.
    fn draw(&mut self, want: &[u32]) -> Vec<Value> {
        self.ask(want);
        let mut tiles = vec![];
        while tiles.len() < want.len() {
            tiles.extend(self.next()["tiles"].as_array().unwrap().clone());
        }
        tiles
    }

    fn signal(&self, sig: i32) {
        // SAFETY: kill takes plain integers and touches no memory.
        unsafe { libc::kill(self.child.id() as i32, sig) };
    }
}

impl Drop for Headless {
    fn drop(&mut self) {
        self.signal(libc::SIGTERM);
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn numbers(tiles: &[Value]) -> Vec<u64> {
    let mut n: Vec<u64> = tiles.iter().map(|t| t["tile"].as_u64().unwrap()).collect();
    n.sort_unstable();
    n
}

fn tiles_dir(tile: &Value) -> PathBuf {
    Path::new(tile["file"].as_str().unwrap()).parent().unwrap().to_path_buf()
}

#[test]
fn only_the_tiles_asked_for_are_drawn() {
    let mut h = Headless::start("asked", &"line\n\n".repeat(600), &["40"], |_, _| {});
    let page = h.next();
    assert_eq!(page["tiles"], serde_json::json!([]), "a tile came before anyone asked");
    let (rows, step) = (page["rows"].as_u64().unwrap(), page["tileRows"].as_u64().unwrap());
    let last = rows.div_ceil(step) as u32 - 1;
    assert!(last > 4, "{last} tiles are too few to tell");
    let tiles = h.draw(&[2, last]);
    assert_eq!(numbers(&tiles), [2, u64::from(last)]);
    let dir = tiles_dir(&tiles[0]);
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
    for t in &tiles {
        let of = if t["tile"] == 2 { step } else { rows - step * u64::from(last) };
        let (w, px) = png_size(t["file"].as_str().unwrap());
        assert_eq!((u64::from(w), u64::from(px)), (page["width"].as_u64().unwrap(), of * page["rowHeight"].as_u64().unwrap()));
    }
    // A tile past the end, and one already drawn, bring nothing.
    assert_eq!(numbers(&h.draw(&[3])), [3]);
    h.ask(&[2, 9999]);
    assert_eq!(numbers(&h.draw(&[1])), [1]);
}

#[test]
fn a_change_brings_the_tiles_in_view_with_the_new_page() {
    let mut h = Headless::start("change", &"line\n\n".repeat(600), &["40"], |_, _| {});
    let first = h.next();
    let old = h.draw(&[0, 1]);
    h.write(&"other\n\n".repeat(700));
    let second = h.next();
    assert!(second["page"].as_u64() > first["page"].as_u64() && second["rows"].as_u64() > first["rows"].as_u64());
    assert_eq!(numbers(second["tiles"].as_array().unwrap()), [0, 1], "the pane would go blank until its next request");
    assert_ne!(second["tiles"][0]["file"], old[0]["file"]);
    // A shorter page has no tile 1.
    h.write("short\n");
    assert_eq!(numbers(h.next()["tiles"].as_array().unwrap()), [0]);
}

fn files(tiles: &[Value]) -> Vec<PathBuf> {
    let of = |v: &Value| v["file"].as_str().map(PathBuf::from);
    let mut f: Vec<PathBuf> = tiles.iter().flat_map(|t| [of(t), of(&t["small"])]).flatten().collect();
    f.sort();
    f.dedup();
    f
}

fn on_disk(dir: &Path) -> Vec<PathBuf> {
    let mut f: Vec<PathBuf> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    f.sort();
    f
}

fn sorted(line: &Value) -> Vec<Value> {
    let mut t = line["tiles"].as_array().unwrap().clone();
    t.sort_by_key(|t| t["tile"].as_u64());
    t
}

fn numbered(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("line {i}\n\n")).collect()
}

#[test]
fn an_edit_keeps_the_files_of_the_tiles_it_left_alone() {
    for args in [&["40"][..], &["40", "--webp"]] {
        let mut lines = numbered(600);
        let mut h = Headless::start(&format!("kept{}", args.len()), &lines.concat(), args, |_, _| {});
        h.next();
        let mut old = h.draw(&[0, 1, 2]);
        old.sort_by_key(|t| t["tile"].as_u64());
        lines[0] = "edited\n\n".into();
        h.write(&lines.concat());
        let new = sorted(&h.next());
        assert_eq!(numbers(&new), [0, 1, 2]);
        assert_ne!(new[0]["file"], old[0]["file"], "the edited tile is stale");
        assert_eq!(new[1..], old[1..], "tiles that look the same were encoded again");
    }
}

#[test]
fn a_tile_file_lasts_one_page_past_its_last_use() {
    let mut lines = numbered(600);
    let mut h = Headless::start("last", &lines.concat(), &["40", "--webp"], |_, _| {});
    h.next();
    let mut before = h.draw(&[0, 1, 2, 3]);
    let dir = tiles_dir(&before[0]);
    for (i, rows) in [600, 600, 600, 5, 600, 5, 5, 600].into_iter().enumerate() {
        lines[0] = format!("edit {i}\n\n");
        h.write(&lines[..rows].concat());
        let now = sorted(&h.next());
        let used = files(&[before, now.clone()].concat());
        // The old files go right after the line is out.
        pty::until(&format!("the wrong tile files are left after edit {i}"), || on_disk(&dir) == used);
        before = now;
    }
}

#[test]
fn a_tile_whose_file_is_gone_is_drawn_again() {
    let mut lines = numbered(600);
    let mut h = Headless::start("gone", &lines.concat(), &["40"], |_, _| {});
    h.next();
    for f in files(&h.draw(&[0, 1])) {
        std::fs::remove_file(f).unwrap();
    }
    lines[0] = "edited\n\n".into();
    h.write(&lines.concat());
    for f in files(&sorted(&h.next())) {
        assert!(f.exists(), "{} is missing", f.display());
    }
}

#[test]
fn a_file_that_comes_back_is_drawn_again() {
    let mut h = Headless::start("back", "# one\n", &["40"], |c, dir| {
        c.env("MDDOG_TRACE", dir.join("trace.log"));
    });
    let first = h.next();
    h.draw(&[0]);
    std::fs::remove_file(h.dir.join("doc.md")).unwrap();
    pty::until("mdd did not see that the file is gone", || std::fs::read_to_string(h.dir.join("trace.log")).unwrap().contains("mark unreadable"));
    h.write("# one\n");
    let second = h.next();
    assert_ne!(first["page"], second["page"]);
    assert_eq!(numbers(second["tiles"].as_array().unwrap()), [0]);
}

#[test]
fn the_tiles_folder_is_private_and_goes_when_the_client_does() {
    for by_signal in [true, false] {
        let mut h = Headless::start(if by_signal { "term" } else { "eof" }, "# one\n", &["40"], |_, _| {});
        h.next();
        let dir = tiles_dir(&h.draw(&[0])[0]);
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&dir).unwrap().permissions()) & 0o777, 0o700);
        if by_signal {
            h.signal(libc::SIGTERM);
        } else {
            drop(h.child.stdin.take());
        }
        h.child.wait().unwrap();
        assert!(!dir.exists(), "the tiles folder outlived the process");
    }
}

#[test]
fn sigusr1_rerenders_with_a_changed_theme_file() {
    let css = |bg: &str| format!(":root{{color-scheme:dark;--mddog-bg:{bg}}}");
    let mut h = Headless::start("reload", "# one\n\ntext\n", &["40"], |c, dir| {
        std::fs::write(dir.join("mddog/config.toml"), "theme = \"mine.css\"\n").unwrap();
        std::fs::write(dir.join("mddog/mine.css"), css("#101010")).unwrap();
        c.env("XDG_CONFIG_HOME", dir);
    });
    h.next();
    let first = corner(&h.draw(&[0])[0]);
    std::fs::write(h.dir.join("mddog/mine.css"), css("#202a44")).unwrap();
    h.signal(libc::SIGUSR1);
    let second = corner(&h.next()["tiles"][0]);
    assert!(h.child.try_wait().unwrap().is_none(), "SIGUSR1 ended mdd --headless");
    assert_eq!(first, [0x10, 0x10, 0x10]);
    assert_eq!(second, [0x20, 0x2a, 0x44], "SIGUSR1 kept the old theme");
}

fn corner(tile: &Value) -> [u8; 3] {
    image::open(tile["file"].as_str().unwrap()).unwrap().to_rgb8().get_pixel(0, 0).0
}

#[test]
fn tiles_fit_the_herdr_storage_limit() {
    let mut h = Headless::start("limit", &"line\n\n".repeat(300), &["200"], |c, _| {
        c.env("TERM_PROGRAM", "herdr");
    });
    assert_eq!(h.next()["keep"], 7);
    for t in h.draw(&[0, 1]) {
        let (w, h) = png_size(t["file"].as_str().unwrap());
        assert!(w as usize * h as usize * 4 <= 8 << 20, "a {w}x{h} tile is over 8 MiB");
    }
}

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/plugins/claude-code/tests/headless.fixture.ts");

/// The page line and the line of its first tile, as one.
fn plugin_line(webp: bool) -> Value {
    let (name, args): (_, &[&str]) = if webp { ("webp", &["40", "--webp"]) } else { ("png", &["40"]) };
    let mut h = Headless::start(name, "# one\n\ntext\n", args, |_, _| {});
    let mut line = h.next();
    let mut tile = h.draw(&[0]).remove(0);
    let name = |v: &Value| format!("/tmp/mddog/{}", Path::new(v.as_str().unwrap()).file_name().unwrap().to_string_lossy());
    tile["file"] = name(&tile["file"]).into();
    if webp {
        tile["small"]["file"] = name(&tile["small"]["file"]).into();
    }
    line["tiles"] = serde_json::json!([tile]);
    line
}

fn shape(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(m.iter().map(|(k, v)| (k.clone(), shape(v))).collect()),
        Value::Array(a) => {
            let mut s: Vec<Value> = a.iter().map(shape).collect();
            s.sort_by_key(ToString::to_string);
            s.dedup();
            Value::Array(s)
        }
        Value::String(_) => "string".into(),
        Value::Number(_) => "number".into(),
        Value::Bool(_) => "bool".into(),
        Value::Null => Value::Null,
    }
}

fn fixture(name: &str) -> Option<Value> {
    let text = std::fs::read_to_string(FIXTURE).ok()?;
    let prefix = format!("export const {name}: Out = ");
    text.lines().find_map(|l| l.strip_prefix(&prefix)).map(|j| serde_json::from_str(j).unwrap())
}

#[test]
fn the_plugin_fixture_matches_what_mdd_prints() {
    let real = [("png", plugin_line(false)), ("webp", plugin_line(true))];
    let ts = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/plugins/claude-code/hooks/headless.ts")).unwrap();
    for (_, line) in &real {
        let protocol = &line["protocol"];
        assert!(ts.contains(&format!("export const PROTOCOL = {protocol}\n")), "hooks/headless.ts doesn't say PROTOCOL = {protocol}, which mdd prints");
    }
    let drifted: Vec<_> = real.iter().filter(|(name, line)| fixture(name).is_none_or(|f| shape(&f) != shape(line) || f["protocol"] != line["protocol"])).collect();
    if drifted.is_empty() {
        return;
    }
    if std::env::var_os("MDDOG_BLESS").is_none() {
        let names: Vec<_> = drifted.iter().map(|(n, _)| *n).collect();
        panic!(
            "mdd --headless now prints a different line than {FIXTURE} holds for {names:?}. Run `MDDOG_BLESS=1 cargo test --test headless` to rewrite it, and bump PROTOCOL in src/headless.rs and hooks/headless.ts if the line's fields changed"
        );
    }
    for (name, line) in &drifted {
        if let Some(f) = fixture(name) {
            assert!(shape(&f) == shape(line) || f["protocol"] != line["protocol"], "the {name} line's fields changed, so bump PROTOCOL in src/headless.rs and hooks/headless.ts before blessing");
        }
    }
    let mut text = String::from("import type { Out } from '../hooks/headless'\n\n");
    for (name, line) in &real {
        text += &format!("export const {name}: Out = {line}\n");
    }
    std::fs::write(FIXTURE, text).unwrap();
}

#[test]
fn headless_ignores_unknown_config_keys_and_theme_tokens_silently() {
    let mut h = Headless::start("unknown", "# one\n", &["40"], |c, dir| {
        std::fs::write(dir.join("mddog/config.toml"), "future_key = 1\ntheme = \"mine.css\"\n").unwrap();
        std::fs::write(dir.join("mddog/mine.css"), ":root{color-scheme:dark;--mddog-tint:#fff}").unwrap();
        c.env("XDG_CONFIG_HOME", dir).stderr(Stdio::piped());
    });
    h.next();
    h.draw(&[0]);
    h.signal(libc::SIGTERM);
    // The plugin shows any stderr line as an error.
    let mut err = String::new();
    std::io::Read::read_to_string(&mut h.child.stderr.take().unwrap(), &mut err).unwrap();
    assert_eq!(err, "");
}
