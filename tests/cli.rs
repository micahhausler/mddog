//! What `mdd` says to bad input, and what a run leaves on the disk.
#![allow(clippy::unwrap_used, reason = "a failed step should fail the test")]

mod pty;

use pty::web::Web;
use pty::*;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("mddog-cli-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for d in ["home", "tmp", "cache"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        Dir(std::fs::canonicalize(&dir).unwrap())
    }

    fn write(&self, name: &str, text: &str) -> PathBuf {
        std::fs::write(self.0.join(name), text).unwrap();
        self.0.join(name)
    }

    fn at(&self, name: &str) -> String {
        self.0.join(name).to_str().unwrap().to_string()
    }

    fn mdd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_mdd"));
        c.current_dir(&self.0).env("HOME", self.at("home")).env("TMPDIR", self.at("tmp")).env("MDDOG_CACHE_DIR", self.at("cache")).env("MDDOG_DISPLAY_SCALE", "1").stdin(Stdio::null());
        c
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

#[test]
fn bad_input_gets_a_message_that_names_the_problem() {
    let d = Dir::new("messages");
    d.write("a.md", "# A\n");
    d.write("b.md", "# B\n");
    d.write("two words.md", "# C\n");
    for (args, code, says) in [
        (&["a.md", "b.md"][..], 2, "can open only one file at a time, but got 2: a.md, b.md"),
        (&["two", "words.md"], 2, "Put quotes around a name that has spaces"),
        (&[""], 2, "the file name is empty"),
        (&[], 2, "no file given, and standard input is empty"),
        (&["-"], 2, "no file given, and standard input is empty"),
        (&["nope.md"], 2, "nope.md: no such file"),
        (&["https://example.com/a.md"], 2, "can't open URLs"),
        (&["--nope"], 2, "unknown option --nope"),
    ] {
        let out = d.mdd().args(args).output().unwrap();
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(err.contains(says), "mdd {args:?} says {err:?}, not {says:?}");
        assert_eq!(out.status.code(), Some(code), "mdd {args:?}");
    }
}

#[test]
fn a_name_with_escape_codes_can_not_steer_the_terminal() {
    let d = Dir::new("escapes");
    let bad = "\u{1b}[31mred\u{7}\u{9b}.md";
    for args in [&[bad][..], &["--render", "out.png", bad], &["--headless", "40", bad], &[bad, "b.md"]] {
        let out = d.mdd().args(args).output().unwrap();
        let err = String::from_utf8(out.stderr).unwrap();
        assert!(err.contains("red") && !err.chars().any(|c| c.is_control() && c != '\n'), "{err:?}");
    }
}

#[test]
fn what_the_usage_line_promises_is_in_the_help() {
    let d = Dir::new("usage");
    let err = String::from_utf8(d.mdd().arg("--nope").output().unwrap().stderr).unwrap();
    let help = String::from_utf8(d.mdd().arg("--help").output().unwrap().stdout).unwrap().to_lowercase();
    let promise = err.split("Run mdd --help for the ").nth(1).unwrap().trim().trim_end_matches('.').to_string();
    for word in promise.split(" and ") {
        assert!(help.contains(&format!("\n{word}\n")), "--help has no {word:?} section, but the usage line names one");
    }
}

#[test]
fn reading_from_the_keyboard_says_so() {
    let v = open("-", 80, &[]);
    wait_for(&v.out, 0, b"reading Markdown from the keyboard");
}

fn headless(c: &mut Command) -> (Process, String) {
    let mut child = c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.as_mut().unwrap()).read_line(&mut line).unwrap();
    (Process::new(child), line)
}

fn field(line: &str, name: &str) -> u64 {
    let v: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
    v[name].as_u64().unwrap()
}

#[test]
fn a_run_writes_only_to_its_own_folders() {
    let d = Dir::new("home");
    d.write("a.md", "# A\n\n![](http://img.test/a.png)\n");
    let web = Web::start([200, 30, 30, 255]);
    let (mut run, _) = headless(d.mdd().args(["--headless", "40", "a.md"]).env("MDDOG_TEST_SERVER", &web.address).env_remove("XDG_CACHE_HOME"));
    let home = d.0.join("home");
    std::fs::create_dir_all(home.join(".cache")).unwrap();
    // On Linux, the gdbus and fc-match that mdd runs may make these.
    let wrote: Vec<String> = [names(&home), names(&home.join(".cache"))].concat().into_iter().filter(|n| ![".cache", "fontconfig"].contains(&n.as_str())).collect();
    assert_eq!(wrote, [""; 0], "mdd wrote to the home folder with MDDOG_CACHE_DIR set");
    assert_eq!(names(&d.0.join("cache")), ["remote"]);
    let head = web.asked.lock().unwrap()[0].to_lowercase();
    assert!(head.contains("(+https://"), "Wikimedia refuses a user agent with no contact address: {head}");
    drop(run.stdin.take());
    run.wait().unwrap();
    assert_eq!(names(&d.0.join("tmp")), [""; 0], "mdd left files behind");
}

#[test]
fn every_mode_removes_what_a_killed_run_left() {
    for mode in ["page", "list", "headless"] {
        let d = Dir::new(&format!("sweep-{mode}"));
        let page = d.write("a.md", "# A\n");
        let gone = {
            let mut c = Command::new("true").spawn().unwrap();
            c.wait().unwrap();
            c.id()
        };
        let tiles = d.0.join(format!("tmp/mddog-tiles-{gone}-ab"));
        std::fs::create_dir(&tiles).unwrap();
        std::fs::create_dir_all(d.0.join("cache/remote")).unwrap();
        let old = d.write("cache/remote/0123456789abcdef", "{}\n");
        std::fs::File::options().write(true).open(&old).unwrap().set_modified(std::time::SystemTime::now() - Duration::from_secs(86_400)).unwrap();
        let env = [("TMPDIR", d.at("tmp")), ("MDDOG_CACHE_DIR", d.at("cache"))];
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let arg = if mode == "page" { page } else { d.0.clone() };
        let _run = if mode == "headless" { Err(headless(d.mdd().args(["--headless", "40", "a.md"]))) } else { Ok(open(arg.to_str().unwrap(), 80, &env)) };
        until(&format!("{mode}: the old tiles stay"), || !tiles.exists());
        until(&format!("{mode}: the old cache entry stays"), || !old.exists());
    }
}

#[test]
fn every_web_image_is_in_the_first_headless_page() {
    let d = Dir::new("images");
    let red = [200, 30, 30, 255];
    d.write("a.md", "![](http://one.test/a.png)\n\ntext\n\n![](http://two.test/slow.png)\n");
    let web = Web::start(red);
    let (mut run, _) = headless(d.mdd().args(["--headless", "40", "a.md"]).env("MDDOG_TEST_SERVER", &web.address));
    writeln!(run.stdin.as_mut().unwrap(), "{{\"want\":[0]}}").unwrap();
    let mut line = String::new();
    BufReader::new(run.stdout.as_mut().unwrap()).read_line(&mut line).unwrap();
    let v: serde_json::Value = serde_json::from_str(&line).unwrap();
    let tile = image::open(v["tiles"][0]["file"].as_str().unwrap()).unwrap().to_rgba8();
    // The page shows sRGB as it is, so the picture's own color says how much of it was drawn.
    let drawn = tile.pixels().filter(|p| p.0 == red).count();
    // The edges fall between pixels.
    assert!(drawn > 2 * 58 * 38, "not every picture is on the page: {drawn} pixels");
}

/// The desktop app's pane has cells of its own, whatever terminal the app was started from.
#[test]
fn a_webp_page_is_the_same_from_any_terminal() {
    let d = Dir::new("webp");
    let page = d.write("a.md", "# A\n\ntext\n");
    let (_run, line) = headless(d.mdd().args(["--headless", "40", "--webp", "a.md"]));
    let v = start(&["--headless", "40", "--webp", page.to_str().unwrap()], None, 80, &[("MDDOG_DISPLAY_SCALE", "1")], false);
    wait_for(&v.out, 0, b"}\r\n");
    let out = String::from_utf8(v.out.lock().unwrap().clone()).unwrap();
    let seen = &out[out.find('{').unwrap()..];
    for f in ["width", "rowHeight", "rows"] {
        assert_eq!(field(seen, f), field(&line, f), "{f}");
    }
}

#[test]
fn a_signal_ends_a_long_headless_render() {
    let d = Dir::new("sigterm");
    d.write("a.md", &"word **bold** `code` [link](x.md)\n\n".repeat(20_000));
    let trace = d.0.join("trace.log");
    let mut run = d.mdd().args(["--headless", "40", "a.md"]).env("MDDOG_TRACE", &trace).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().map(Process::new).unwrap();
    until("mdd did not read the page", || std::fs::read_to_string(&trace).unwrap_or_default().contains("mark read"));
    signal(run.id() as i32, libc::SIGTERM);
    let sent = Instant::now();
    exits(&mut run);
    // The render alone takes many times as long.
    assert!(sent.elapsed() < Duration::from_secs(5), "the render ran on for {:?}", sent.elapsed());
}
